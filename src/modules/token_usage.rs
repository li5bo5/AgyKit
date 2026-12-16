use crate::events::{self, AppEvent};
use crate::modules::antigravity_paths::{
    conversations_dir, db_fingerprint, db_latest_mtime_sec,
};
use crate::modules::{atomic_write, data_paths, logger};
use crate::utils::protobuf;
use chrono::{Duration as ChronoDuration, Local, NaiveDate, TimeZone};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LEDGER_FILE_NAME: &str = "token_usage.json";
const LEDGER_VERSION: u32 = 1;
/// 仅只读统计 `steps` 表 `step_type = 15`（模型响应）且 `status = 3`（已完成）的轻量 `metadata`，
/// 避免与 `gen_metadata` 重复累加；子代理会话为独立 `.db` 文件，跨库无重复。
const STEP_TYPE_PLANNER_RESPONSE: i64 = 15;
const STEP_STATUS_DONE: i64 = 3;
/// 流式生成步骤最大宽限期（秒）：超过此时间仍停留在未完成态（0/1/2）视为宿主异常中断残留，游标不再阻塞
const STALE_INFLIGHT_STEP_SECS: u64 = 1800;
/// 外部被动检测到邮箱变化时，若距上次活跃确认超过该阈值，则将未监控空窗期标为未归属，防离线换号错记
const EXTERNAL_SWITCH_GAP_SECS: u64 = 30;
const ACTIVE_SYNC_INTERVAL: Duration = Duration::from_secs(15);
const IDLE_SYNC_INTERVAL: Duration = Duration::from_secs(120);
const MAX_GEN_ROWS_FOR_MODEL_LOOKUP: usize = 512;

/// 未归属账号在账本中的内部键（历史存量或离线跨号未确认增量）
pub const UNATTRIBUTED_ACCOUNT_KEY: &str = "";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageRange {
    Today,
    Last7Days,
    Last30Days,
    All,
}

impl UsageRange {
    pub fn from_index(idx: i32) -> Self {
        match idx {
            0 => Self::Today,
            1 => Self::Last7Days,
            2 => Self::Last30Days,
            _ => Self::All,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::Today => 0,
            Self::Last7Days => 1,
            Self::Last30Days => 2,
            Self::All => 3,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenBucket {
    #[serde(default)]
    pub uncached_in: u64,
    #[serde(default)]
    pub cached_in: u64,
    #[serde(default)]
    pub think: u64,
    #[serde(default)]
    pub out: u64,
    #[serde(default)]
    pub call_count: u64,
}

impl TokenBucket {
    pub fn actual_tokens(&self) -> u64 {
        self.uncached_in
            .saturating_add(self.think)
            .saturating_add(self.out)
    }

    fn total_input_tokens(&self) -> u64 {
        self.uncached_in.saturating_add(self.cached_in)
    }

    pub fn total_with_cache(&self) -> u64 {
        self.actual_tokens().saturating_add(self.cached_in)
    }

    pub fn cache_hit_pct(&self) -> Option<f64> {
        let total_in = self.total_input_tokens();
        if total_in == 0 {
            None
        } else {
            Some((self.cached_in as f64 / total_in as f64) * 100.0)
        }
    }

    fn add_assign(&mut self, other: &TokenBucket) {
        self.uncached_in = self.uncached_in.saturating_add(other.uncached_in);
        self.cached_in = self.cached_in.saturating_add(other.cached_in);
        self.think = self.think.saturating_add(other.think);
        self.out = self.out.saturating_add(other.out);
        self.call_count = self.call_count.saturating_add(other.call_count);
    }

    fn is_zero(&self) -> bool {
        self.uncached_in == 0 && self.cached_in == 0 && self.think == 0 && self.out == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct AccountTimelineEntry {
    start_epoch_sec: u64,
    /// 小写邮箱；空串表示未归属区间
    email: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ConvCursor {
    #[serde(default)]
    fingerprint: String,
    #[serde(default = "default_last_idx")]
    last_idx: i64,
}

fn default_version() -> u32 {
    LEDGER_VERSION
}

fn default_last_idx() -> i64 {
    -1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenUsageLedger {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    baseline_initialized: bool,
    #[serde(default)]
    account_timeline: Vec<AccountTimelineEntry>,
    #[serde(default)]
    model_names: BTreeMap<u64, String>,
    #[serde(default)]
    cursors: BTreeMap<String, ConvCursor>,
    /// 本地日期 `"YYYY-MM-DD"` -> `account_key`（空串表示未归属）-> `model_id` 字符串 -> 聚合桶
    #[serde(default)]
    daily_buckets: BTreeMap<String, BTreeMap<String, BTreeMap<String, TokenBucket>>>,
    #[serde(default)]
    last_synced_epoch_sec: u64,
    /// 上一次确认到活跃登录邮箱的 Unix 秒（用于判断离线换号空窗期）
    #[serde(default)]
    last_email_confirmed_epoch_sec: u64,
}

impl Default for TokenUsageLedger {
    fn default() -> Self {
        Self {
            version: LEDGER_VERSION,
            baseline_initialized: false,
            account_timeline: Vec::new(),
            model_names: BTreeMap::new(),
            cursors: BTreeMap::new(),
            daily_buckets: BTreeMap::new(),
            last_synced_epoch_sec: 0,
            last_email_confirmed_epoch_sec: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccountModelUsage {
    pub model_name: String,
    pub bucket: TokenBucket,
    /// 占所属账号实际消耗的百分比（`0.0..=100.0`；无实际消耗时回退含缓存总量）
    pub share_of_account_pct: f64,
    pub is_unknown_model: bool,
}

#[derive(Debug, Clone)]
pub struct AccountUsageGroup {
    /// 小写邮箱，空串代表 `未归属`
    pub account_key: String,
    pub bucket: TokenBucket,
    /// 占全局实际消耗的百分比（`0.0..=100.0`；无实际消耗时回退含缓存总量）
    pub share_pct: f64,
    pub models: Vec<AccountModelUsage>,
}

#[derive(Debug, Clone)]
pub struct UsageSummary {
    pub range: UsageRange,
    pub total: TokenBucket,
    pub account_groups: Vec<AccountUsageGroup>,
    /// 按账号时间线倒序去重后的小写邮箱列表（最新在前，供统计页按最近使用顺序排列）
    pub recent_account_order: Vec<String>,
    pub last_synced_epoch_sec: u64,
    pub syncing: bool,
    pub baseline_initialized: bool,
    pub load_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedStepUsage {
    model_id: u64,
    uncached_in: u64,
    cached_in: u64,
    think: u64,
    out: u64,
    timestamp_sec: u64,
}

#[derive(Default)]
struct LedgerRuntime {
    loaded: bool,
    ledger: TokenUsageLedger,
    /// 熔断标志：磁盘账本读取或解析失败时置 Some，严禁覆写原文件
    load_error: Option<String>,
    /// 本次进程内各会话已查过仍无展示名的 `conv_id -> {model_id}`，O(1) 跳过重复扫描 `gen_metadata` 大 Blob
    unresolved_model_lookups: HashMap<String, HashSet<u64>>,
}

static LEDGER_STATE: OnceLock<Mutex<LedgerRuntime>> = OnceLock::new();
static SYNC_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static BG_STARTED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SYNC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static WAKE_SIGNAL: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

fn ledger_state() -> &'static Mutex<LedgerRuntime> {
    LEDGER_STATE.get_or_init(|| Mutex::new(LedgerRuntime::default()))
}

fn sync_lock() -> &'static Mutex<()> {
    SYNC_LOCK.get_or_init(|| Mutex::new(()))
}

fn wake_signal() -> &'static (Mutex<bool>, Condvar) {
    WAKE_SIGNAL.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn now_epoch_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn ledger_file_path() -> Result<PathBuf, String> {
    Ok(data_paths::get_data_dir()?.join(LEDGER_FILE_NAME))
}

fn conversations_dir_path() -> Option<PathBuf> {
    conversations_dir()
}

fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    (!trimmed.is_empty() && trimmed.contains('@')).then_some(trimmed)
}

fn epoch_sec_to_local_date(epoch_sec: u64) -> String {
    let sec = i64::try_from(epoch_sec).unwrap_or(0);
    if sec > 0 {
        if let Some(dt) = Local.timestamp_opt(sec, 0).single() {
            return dt.format("%Y-%m-%d").to_string();
        }
    }
    Local::now().format("%Y-%m-%d").to_string()
}

fn load_ledger_from_path(path: &Path) -> Result<TokenUsageLedger, String> {
    match fs::read_to_string(path) {
        Ok(content) => {
            if content.trim().is_empty() {
                if atomic_write::restore_from_backup(path)? {
                    let restored = fs::read_to_string(path)
                        .map_err(|e| format!("回滚后读取用量账本失败: {}", e))?;
                    return serde_json::from_str::<TokenUsageLedger>(&restored)
                        .map_err(|e| format!("回滚后解析用量账本失败: {}", e));
                }
                return Err("用量账本文件为空".to_string());
            }
            let mut ledger =
                atomic_write::parse_json_with_auto_restore::<TokenUsageLedger>(path, &content)
                    .map_err(|e| format!("解析用量账本失败: {}", e))?;
            if ledger.version == 0 {
                ledger.version = LEDGER_VERSION;
            }
            ledger
                .account_timeline
                .sort_by_key(|entry| entry.start_epoch_sec);
            Ok(ledger)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TokenUsageLedger::default()),
        Err(err) => Err(format!("读取用量账本失败: {}", err)),
    }
}

fn serialize_ledger_json(ledger: &TokenUsageLedger) -> Result<String, String> {
    serde_json::to_string(ledger).map_err(|e| format!("序列化用量账本失败: {}", e))
}

fn write_serialized_ledger_to_path(path: &Path, json: &str) -> Result<(), String> {
    atomic_write::write_string_atomic(path, json)
}

fn ensure_loaded_locked(rt: &mut LedgerRuntime, path: &Path) {
    if rt.loaded {
        return;
    }
    rt.loaded = true;
    match load_ledger_from_path(path) {
        Ok(ledger) => {
            rt.ledger = ledger;
            rt.load_error = None;
        }
        Err(err) => {
            logger::log_error(&format!(
                "[TokenUsage] 读取账本失败，已触发熔断保护（绝不覆写磁盘）: {}",
                err
            ));
            rt.load_error = Some(err);
        }
    }
}

/// 解析 `steps.metadata`（`step_type = 15`）黑盒 Protobuf：`sm.9` 为用量对象（`1` 模型、`2` 未缓存输入、`3` 总生成、`5` 缓存输入、`9` 思考、`10` 输出），
/// `sm.11` 为备用模型枚举；时间戳优先 `sm.7`（完成时间 `t7`），未命中时惰性回退 `sm.1`（创建时间 `t1`）与 `fallback_epoch_sec`。
fn parse_step15_usage(meta_bytes: &[u8], fallback_epoch_sec: u64) -> Option<ParsedStepUsage> {
    let meta = protobuf::parse_planner_step_meta(meta_bytes);
    if !meta.has_usage {
        return None;
    }

    let (think, out) = meta.think_and_out();
    if meta.uncached_in == 0 && meta.cached_in == 0 && think == 0 && out == 0 {
        return None;
    }

    let anchor = if meta.finished_sec > 0.0 {
        meta.finished_sec.floor() as u64
    } else if meta.created_sec > 0.0 {
        meta.created_sec.floor() as u64
    } else {
        fallback_epoch_sec
    };

    Some(ParsedStepUsage {
        model_id: meta.model_id,
        uncached_in: meta.uncached_in,
        cached_in: meta.cached_in,
        think,
        out,
        timestamp_sec: anchor,
    })
}

/// 提取 `sm.1` 创建时间 `t1`，用于判断未完成步骤是否超过宽限期（宿主崩溃残留）。
fn parse_step15_created_sec(meta_bytes: &[u8]) -> Option<u64> {
    let meta = protobuf::parse_planner_step_meta(meta_bytes);
    (meta.created_sec > 0.0).then_some(meta.created_sec.floor() as u64)
}

/// 流式扫描 `gen_metadata.data`：仅读取 `.1.3`（模型枚举）与 `.1.21`（展示名），
/// 通过 `skip_field` 跳过大体积提示词字段，避免整块解包带来内存与 CPU 峰值。
fn extract_model_name_from_gen_blob(data: &[u8]) -> Option<(u64, String)> {
    let m1 = find_pb_len_delim_field(data, 1)?;
    let mut model_id: Option<u64> = None;
    let mut display_name: Option<String> = None;
    let mut offset = 0usize;
    while offset < m1.len() {
        let (tag, after_tag) = protobuf::read_varint(m1, offset).ok()?;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        if fn_num == 0 {
            break;
        }
        match (fn_num, wt) {
            (3, 0) => {
                let (val, next) = protobuf::read_varint(m1, after_tag).ok()?;
                if val > 0 {
                    model_id = Some(val);
                }
                offset = next;
            }
            (21, 2) => {
                let (slice, end) = protobuf::read_len_delim(m1, after_tag).ok()?;
                if let Ok(text) = std::str::from_utf8(slice) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty()
                        && trimmed.len() <= 96
                        && !trimmed.chars().any(char::is_control)
                    {
                        display_name = Some(trimmed.to_string());
                    }
                }
                offset = end;
            }
            _ => {
                offset = protobuf::skip_field(m1, after_tag, wt).ok()?;
            }
        }
        if model_id.is_some() && display_name.is_some() {
            break;
        }
    }
    Some((model_id?, display_name?))
}

fn find_pb_len_delim_field(buf: &[u8], target_field: u32) -> Option<&[u8]> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let (tag, after_tag) = protobuf::read_varint(buf, offset).ok()?;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        if fn_num == 0 {
            break;
        }
        if fn_num == target_field && wt == 2 {
            let (slice, _) = protobuf::read_len_delim(buf, after_tag).ok()?;
            return Some(slice);
        }
        offset = protobuf::skip_field(buf, after_tag, wt).ok()?;
    }
    None
}

fn lookup_missing_model_names_in_conn(
    conn: &Connection,
    missing: &HashSet<u64>,
) -> HashMap<u64, String> {
    let mut found = HashMap::new();
    if missing.is_empty() {
        return found;
    }
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT data FROM gen_metadata ORDER BY idx DESC LIMIT {}",
        MAX_GEN_ROWS_FOR_MODEL_LOOKUP
    )) else {
        return found;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return found;
    };
    while let Ok(Some(row)) = rows.next() {
        let Ok(bytes) = row.get::<_, Vec<u8>>(0) else {
            continue;
        };
        if let Some((mid, name)) = extract_model_name_from_gen_blob(&bytes) {
            if missing.contains(&mid) && !found.contains_key(&mid) {
                found.insert(mid, name);
                if found.len() == missing.len() {
                    break;
                }
            }
        }
    }
    found
}

struct SingleDbScanResult {
    new_steps: Vec<ParsedStepUsage>,
    new_last_idx: i64,
    hit_inflight_step: bool,
    resolved_models: HashMap<u64, String>,
    attempted_unresolved_models: Vec<u64>,
}

fn scan_single_conversation_db(
    db_path: &Path,
    prev_last_idx: i64,
    known_model_ids: &HashSet<u64>,
    skip_lookup_models: &HashSet<u64>,
    now_sec: u64,
) -> Option<SingleDbScanResult> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));

    let fallback_ts = db_latest_mtime_sec(db_path).floor().max(0.0) as u64;
    let mut stmt = conn
        .prepare(
            "SELECT idx, status, metadata FROM steps \
             WHERE step_type = ?1 AND idx > ?2 \
             ORDER BY idx ASC",
        )
        .ok()?;

    let mut rows = stmt
        .query(rusqlite::params![STEP_TYPE_PLANNER_RESPONSE, prev_last_idx])
        .ok()?;

    let mut new_steps = Vec::new();
    let mut new_last_idx = prev_last_idx;
    let mut hit_inflight_step = false;
    let mut missing_models: HashSet<u64> = HashSet::new();

    while let Ok(Some(row)) = rows.next() {
        let Ok(idx) = row.get::<_, i64>(0) else {
            continue;
        };
        let status = row.get::<_, i64>(1).unwrap_or(0);
        let meta_opt = row.get::<_, Option<Vec<u8>>>(2).ok().flatten();

        if status == STEP_STATUS_DONE {
            if let Some(ref meta) = meta_opt {
                if let Some(parsed) = parse_step15_usage(meta, fallback_ts) {
                    if parsed.model_id > 0
                        && !known_model_ids.contains(&parsed.model_id)
                        && !skip_lookup_models.contains(&parsed.model_id)
                    {
                        missing_models.insert(parsed.model_id);
                    }
                    new_steps.push(parsed);
                }
            }
            new_last_idx = idx;
        } else if (0..=2).contains(&status) {
            // 流式生成中的步骤：若在宽限期内则停步等待写完；超时视为异常中断残留直接跳过
            let is_stale = meta_opt
                .as_deref()
                .and_then(parse_step15_created_sec)
                .is_some_and(|t1| now_sec.saturating_sub(t1) >= STALE_INFLIGHT_STEP_SECS);
            if is_stale {
                new_last_idx = idx;
            } else {
                hit_inflight_step = true;
                break;
            }
        } else {
            // 终态错误/取消步骤（status > 3 等）：不计入用量，直接推进游标
            new_last_idx = idx;
        }
    }

    drop(rows);
    drop(stmt);

    let resolved_models = if missing_models.is_empty() {
        HashMap::new()
    } else {
        lookup_missing_model_names_in_conn(&conn, &missing_models)
    };
    let attempted_unresolved_models: Vec<u64> = missing_models
        .into_iter()
        .filter(|id| !resolved_models.contains_key(id))
        .collect();

    Some(SingleDbScanResult {
        new_steps,
        new_last_idx,
        hit_inflight_step,
        resolved_models,
        attempted_unresolved_models,
    })
}

fn push_timeline_entry(ledger: &mut TokenUsageLedger, start_epoch_sec: u64, email: String) -> bool {
    if let Some(last) = ledger.account_timeline.last() {
        if last.email == email {
            return false;
        }
        let clamped_ts = start_epoch_sec.max(last.start_epoch_sec);
        if clamped_ts == last.start_epoch_sec {
            // 同秒或时钟回拨时覆盖末项，保持时间线 start_epoch_sec 严格递增（供二分查找）
            if let Some(last_mut) = ledger.account_timeline.last_mut() {
                last_mut.email = email;
            }
            return true;
        }
        ledger.account_timeline.push(AccountTimelineEntry {
            start_epoch_sec: clamped_ts,
            email,
        });
        true
    } else {
        ledger.account_timeline.push(AccountTimelineEntry {
            start_epoch_sec,
            email,
        });
        true
    }
}

/// 更新账号时间线：当 `explicit_switch` 为 false 且距上次确认超过 `EXTERNAL_SWITCH_GAP_SECS` 发生邮箱变化时，
/// 先在 `last_email_confirmed_epoch_sec + 1` 插入未归属区间，避免将离线换号期间的调用错记给旧账号。
fn apply_observed_email(
    ledger: &mut TokenUsageLedger,
    email: &str,
    now_sec: u64,
    explicit_switch: bool,
) -> bool {
    let Some(norm) = normalize_email(email) else {
        return false;
    };
    let mut changed = false;
    if !explicit_switch {
        let prev_email = ledger
            .account_timeline
            .last()
            .map(|e| e.email.as_str())
            .unwrap_or("");
        if !prev_email.is_empty()
            && prev_email != norm
            && ledger.last_email_confirmed_epoch_sec > 0
            && now_sec.saturating_sub(ledger.last_email_confirmed_epoch_sec)
                > EXTERNAL_SWITCH_GAP_SECS
        {
            changed |= push_timeline_entry(
                ledger,
                ledger.last_email_confirmed_epoch_sec.saturating_add(1),
                UNATTRIBUTED_ACCOUNT_KEY.to_string(),
            );
        }
    }
    changed |= push_timeline_entry(ledger, now_sec, norm);
    ledger.last_email_confirmed_epoch_sec = ledger.last_email_confirmed_epoch_sec.max(now_sec);
    changed
}

/// 按 `start_epoch_sec` 升序时间线二分查找 `timestamp_sec` 对应的活跃账号；早于起点或时间戳为 0 返回空串（未归属）。
fn resolve_account_for_timestamp(timeline: &[AccountTimelineEntry], timestamp_sec: u64) -> &str {
    if timeline.is_empty() || timestamp_sec == 0 {
        return UNATTRIBUTED_ACCOUNT_KEY;
    }
    let pos = timeline.partition_point(|entry| entry.start_epoch_sec <= timestamp_sec);
    if pos == 0 {
        UNATTRIBUTED_ACCOUNT_KEY
    } else {
        timeline[pos - 1].email.as_str()
    }
}

fn add_step_to_ledger(
    ledger: &mut TokenUsageLedger,
    step: &ParsedStepUsage,
    account_key: &str,
    date_key: String,
) {
    let model_key = step.model_id.to_string();
    let bucket = ledger
        .daily_buckets
        .entry(date_key)
        .or_default()
        .entry(account_key.to_string())
        .or_default()
        .entry(model_key)
        .or_default();
    bucket.uncached_in = bucket.uncached_in.saturating_add(step.uncached_in);
    bucket.cached_in = bucket.cached_in.saturating_add(step.cached_in);
    bucket.think = bucket.think.saturating_add(step.think);
    bucket.out = bucket.out.saturating_add(step.out);
    bucket.call_count = bucket.call_count.saturating_add(1);
}

fn detect_current_active_email() -> Option<String> {
    if let Some(email) = crate::modules::antigravity_capsule::get_verified_ls_email_public() {
        if let Some(norm) = normalize_email(&email) {
            return Some(norm);
        }
    }
    if let Ok(path) = crate::modules::antigravity_paths::legacy_state_db_path() {
        if let Some(email) = crate::modules::db::read_state_db_user_email(&path) {
            if let Some(norm) = normalize_email(&email) {
                return Some(norm);
            }
        }
    }
    if let Ok(path) = crate::modules::antigravity_paths::app_storage_json_path() {
        if let Some(email) = crate::modules::db::read_app_storage_last_login_email(&path) {
            if let Some(norm) = normalize_email(&email) {
                return Some(norm);
            }
        }
    }
    None
}

fn collect_conversation_db_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let p = Path::new(name_str);
        if !p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("db")) {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let conv_id = stem.trim();
        if conv_id.is_empty() || !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        files.push((conv_id.to_string(), entry.path()));
    }
    files
}

pub fn observe_live_account_email(email: &str) {
    let Some(norm) = normalize_email(email) else {
        return;
    };
    let Ok(path) = ledger_file_path() else {
        return;
    };
    let now_sec = now_epoch_sec();

    // 快路径：邮箱未变化时仅在内存刷新确认时间戳，无需争用 SYNC_LOCK 或写盘
    if let Ok(mut rt) = ledger_state().lock() {
        ensure_loaded_locked(&mut rt, &path);
        if rt.load_error.is_some() || !rt.ledger.baseline_initialized {
            return;
        }
        if rt
            .ledger
            .account_timeline
            .last()
            .is_some_and(|last| last.email == norm)
        {
            rt.ledger.last_email_confirmed_epoch_sec =
                rt.ledger.last_email_confirmed_epoch_sec.max(now_sec);
            return;
        }
    }

    // 慢路径：邮箱变化需写盘，统一持 SYNC_LOCK -> LEDGER_STATE 锁序并在锁内序列化，杜绝与扫描写盘乱序覆盖
    let Ok(_sync_guard) = sync_lock().lock() else {
        return;
    };
    let serialized = {
        let Ok(mut rt) = ledger_state().lock() else {
            return;
        };
        ensure_loaded_locked(&mut rt, &path);
        if rt.load_error.is_some() || !rt.ledger.baseline_initialized {
            return;
        }
        if !apply_observed_email(&mut rt.ledger, &norm, now_sec, false) {
            return;
        }
        serialize_ledger_json(&rt.ledger)
    };
    match serialized {
        Ok(json) => {
            if let Err(err) = write_serialized_ledger_to_path(&path, &json) {
                logger::log_warn(&format!("[TokenUsage] 保存账号时间线失败: {}", err));
            }
        }
        Err(err) => logger::log_warn(&format!("[TokenUsage] {}", err)),
    }
}

/// 显式切换或确认登录账号时调用（切号、本机导入、原生登录），不插入离线未归属空窗期。
pub fn record_explicit_account_switch(email: &str) {
    let Some(norm) = normalize_email(email) else {
        return;
    };
    let Ok(path) = ledger_file_path() else {
        return;
    };
    let now_sec = now_epoch_sec();
    let Ok(_sync_guard) = sync_lock().lock() else {
        return;
    };
    let serialized = {
        let Ok(mut rt) = ledger_state().lock() else {
            return;
        };
        ensure_loaded_locked(&mut rt, &path);
        if rt.load_error.is_some() || !rt.ledger.baseline_initialized {
            // 基线尚未初始化时暂不写入时间线，交由首次基线扫描收尾时统一锚定当前账号
            return;
        }
        if !apply_observed_email(&mut rt.ledger, &norm, now_sec, true) {
            return;
        }
        serialize_ledger_json(&rt.ledger)
    };
    match serialized {
        Ok(json) => {
            if let Err(err) = write_serialized_ledger_to_path(&path, &json) {
                logger::log_warn(&format!("[TokenUsage] 保存切号时间线失败: {}", err));
            }
        }
        Err(err) => logger::log_warn(&format!("[TokenUsage] {}", err)),
    }
}

/// 切号关端释放文件锁之后、写入目标账号快照之前同步调用，将原热账号末尾调用及时入账。
pub fn flush_before_account_switch(outgoing_email: Option<&str>) {
    let Some(conv_dir) = conversations_dir_path() else {
        return;
    };
    let Ok(ledger_path) = ledger_file_path() else {
        return;
    };
    let forced_email = outgoing_email.and_then(normalize_email);
    let _ = sync_conversations_in_dir(&conv_dir, &ledger_path, forced_email.as_deref(), false);
}

struct InFlightGuard;
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        SYNC_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// 立即执行一次只读增量同步，返回账本是否发生变更。
pub fn sync_now() -> Result<bool, String> {
    let Some(conv_dir) = conversations_dir_path() else {
        return Ok(false);
    };
    let ledger_path = ledger_file_path()?;
    let active_email = detect_current_active_email();
    sync_conversations_in_dir(&conv_dir, &ledger_path, active_email.as_deref(), false)
}

/// 清空已累计的 Token 用量桶，但保留各会话最新游标（`fingerprint` + `last_idx`）与模型名称映射，
/// 确保清空后刷新或后台轮询不会把已有历史步骤重算回来，而后续新产生的 `idx > last_idx` 步骤正常累加。
pub fn clear_usage_data() -> Result<(), String> {
    let conv_dir = conversations_dir_path();
    let ledger_path = ledger_file_path()?;
    let active_email = detect_current_active_email();
    {
        let _sync_guard = sync_lock()
            .lock()
            .map_err(|_| "Token 用量同步锁已损坏".to_string())?;
        SYNC_IN_FLIGHT.store(true, Ordering::SeqCst);
        let _in_flight = InFlightGuard;
        clear_usage_with_state(
            ledger_state(),
            conv_dir.as_deref(),
            &ledger_path,
            active_email.as_deref(),
        )?;
    }
    events::emit(AppEvent::TokenUsageUpdated);
    Ok(())
}

fn clear_usage_with_state(
    state: &Mutex<LedgerRuntime>,
    conv_dir: Option<&Path>,
    ledger_path: &Path,
    observed_email: Option<&str>,
) -> Result<(), String> {
    if let Some(dir) = conv_dir {
        let _ = sync_conversations_with_state(
            state,
            dir,
            ledger_path,
            observed_email,
            false,
            false,
        )?;
    }

    let now_sec = now_epoch_sec();
    let json = {
        let mut rt = state
            .lock()
            .map_err(|_| "Token 用量状态锁已损坏".to_string())?;
        ensure_loaded_locked(&mut rt, ledger_path);
        if let Some(ref err) = rt.load_error {
            return Err(err.clone());
        }

        if let Some(email) = observed_email {
            apply_observed_email(&mut rt.ledger, email, now_sec, true);
        }

        rt.ledger.daily_buckets.clear();
        rt.ledger.baseline_initialized = true;
        if let Some(last) = rt.ledger.account_timeline.pop() {
            rt.ledger.account_timeline.clear();
            if !last.email.is_empty() {
                rt.ledger.account_timeline.push(last);
            }
        }
        rt.ledger.last_synced_epoch_sec = now_sec;
        serialize_ledger_json(&rt.ledger)?
    };

    write_serialized_ledger_to_path(ledger_path, &json)
}

fn sync_conversations_in_dir(
    conv_dir: &Path,
    ledger_path: &Path,
    observed_email: Option<&str>,
    pace_baseline: bool,
) -> Result<bool, String> {
    let _sync_guard = sync_lock()
        .lock()
        .map_err(|_| "Token 用量同步锁已损坏".to_string())?;

    SYNC_IN_FLIGHT.store(true, Ordering::SeqCst);
    let _in_flight = InFlightGuard;

    sync_conversations_with_state(
        ledger_state(),
        conv_dir,
        ledger_path,
        observed_email,
        pace_baseline,
        true,
    )
}

fn sync_conversations_with_state(
    state: &Mutex<LedgerRuntime>,
    conv_dir: &Path,
    ledger_path: &Path,
    observed_email: Option<&str>,
    pace_baseline: bool,
    persist_to_disk: bool,
) -> Result<bool, String> {
    let db_candidates: Vec<(String, PathBuf, String)> = collect_conversation_db_files(conv_dir)
        .into_iter()
        .filter_map(|(conv_id, db_path)| {
            let fp = db_fingerprint(&db_path)?;
            Some((conv_id, db_path, fp))
        })
        .collect();

    type PendingDbScan = (String, PathBuf, String, i64, HashSet<u64>);
    let (is_baseline, pending_dbs, mut known_model_ids): (bool, Vec<PendingDbScan>, HashSet<u64>) =
    {
        let mut rt = state
            .lock()
            .map_err(|_| "Token 用量状态锁已损坏".to_string())?;
        ensure_loaded_locked(&mut rt, ledger_path);
        if let Some(ref err) = rt.load_error {
            return Err(err.clone());
        }
        let is_baseline = !rt.ledger.baseline_initialized;
        let mut pending = Vec::new();
        for (conv_id, db_path, fp) in db_candidates {
            let prev = rt.ledger.cursors.get(&conv_id);
            if prev.is_some_and(|c| c.fingerprint == fp) {
                continue;
            }
            let prev_last_idx = prev.map(|c| c.last_idx).unwrap_or(-1);
            let skip_models = rt
                .unresolved_model_lookups
                .get(&conv_id)
                .cloned()
                .unwrap_or_default();
            pending.push((conv_id, db_path, fp, prev_last_idx, skip_models));
        }
        let known = if pending.is_empty() {
            HashSet::new()
        } else {
            rt.ledger.model_names.keys().copied().collect()
        };
        (is_baseline, pending, known)
    };

    let now_sec = now_epoch_sec();
    let mut scanned_updates: Vec<(String, String, SingleDbScanResult)> = Vec::new();
    let mut newly_resolved_models: HashMap<u64, String> = HashMap::new();

    for (conv_id, db_path, fp, prev_last_idx, skip_models) in pending_dbs {
        if pace_baseline && STOP_REQUESTED.load(Ordering::SeqCst) {
            return Ok(false);
        }

        if let Some(res) = scan_single_conversation_db(
            &db_path,
            prev_last_idx,
            &known_model_ids,
            &skip_models,
            now_sec,
        ) {
            for (mid, name) in &res.resolved_models {
                known_model_ids.insert(*mid);
                newly_resolved_models.insert(*mid, name.clone());
            }
            scanned_updates.push((conv_id, fp, res));
        }

        if pace_baseline {
            std::thread::yield_now();
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    let finish_sec = now_epoch_sec();
    let (changed, json_to_save) = {
        let mut rt = state
            .lock()
            .map_err(|_| "Token 用量状态锁已损坏".to_string())?;
        if let Some(ref err) = rt.load_error {
            return Err(err.clone());
        }

        let mut dirty = false;

        if !is_baseline {
            if let Some(email) = observed_email {
                dirty |= apply_observed_email(&mut rt.ledger, email, finish_sec, false);
            }
        }

        for (mid, name) in newly_resolved_models {
            if rt.ledger.model_names.get(&mid).map(String::as_str) != Some(name.as_str()) {
                rt.ledger.model_names.insert(mid, name);
                dirty = true;
            }
        }

        for (conv_id, fp, res) in scanned_updates {
            if !res.attempted_unresolved_models.is_empty() {
                rt.unresolved_model_lookups
                    .entry(conv_id.clone())
                    .or_default()
                    .extend(res.attempted_unresolved_models);
            }
            for step in &res.new_steps {
                let account_key = if is_baseline {
                    UNATTRIBUTED_ACCOUNT_KEY.to_string()
                } else {
                    resolve_account_for_timestamp(&rt.ledger.account_timeline, step.timestamp_sec)
                        .to_string()
                };
                let date_key = epoch_sec_to_local_date(step.timestamp_sec);
                add_step_to_ledger(&mut rt.ledger, step, &account_key, date_key);
                dirty = true;
            }

            let entry = rt.ledger.cursors.entry(conv_id).or_default();
            if res.new_last_idx > entry.last_idx {
                entry.last_idx = res.new_last_idx;
                dirty = true;
            }
            // 若命中流式未完成步骤，不固化 fingerprint，确保下轮继续复检直至写完
            if !res.hit_inflight_step && entry.fingerprint != fp {
                entry.fingerprint = fp;
                dirty = true;
            }
        }

        if is_baseline {
            rt.ledger.baseline_initialized = true;
            if let Some(email) = observed_email {
                apply_observed_email(&mut rt.ledger, email, finish_sec, true);
            }
            dirty = true;
        }

        rt.ledger.last_synced_epoch_sec = finish_sec;
        if dirty && persist_to_disk {
            (true, Some(serialize_ledger_json(&rt.ledger)?))
        } else {
            (dirty, None)
        }
    };

    if let Some(ref json) = json_to_save {
        write_serialized_ledger_to_path(ledger_path, json)?;
    }
    Ok(changed)
}

fn resolve_model_display_name(model_names: &BTreeMap<u64, String>, model_id: u64) -> String {
    if model_id == 0 {
        return "未知模型".to_string();
    }
    model_names
        .get(&model_id)
        .cloned()
        .unwrap_or_else(|| format!("模型 #{}", model_id))
}

/// 仅剥离末尾思考深度括号（如 `(High)`、`(Thinking)`），将同模型不同思考深度归并统计，保留其他后缀与基础型号。
fn normalize_base_model_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some((prefix, qual)) = without_close.rsplit_once('(') {
            let q = qual.trim();
            let is_effort_qualifier = [
                "low",
                "medium",
                "med",
                "high",
                "xhigh",
                "x-high",
                "extra high",
                "minimal",
                "min",
                "max",
                "thinking",
                "non-thinking",
                "no thinking",
                "standard",
            ]
            .iter()
            .any(|target| q.eq_ignore_ascii_case(target));
            if is_effort_qualifier {
                let base = prefix.trim();
                if !base.is_empty() {
                    return base.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

fn aggregate_ledger_for_range(
    ledger: &TokenUsageLedger,
    range: UsageRange,
    today: NaiveDate,
    syncing: bool,
    load_error: Option<String>,
) -> UsageSummary {
    let min_date: Option<String> = match range {
        UsageRange::Today => Some(today.format("%Y-%m-%d").to_string()),
        UsageRange::Last7Days => {
            Some((today - ChronoDuration::days(6)).format("%Y-%m-%d").to_string())
        }
        UsageRange::Last30Days => {
            Some((today - ChronoDuration::days(29)).format("%Y-%m-%d").to_string())
        }
        UsageRange::All => None,
    };

    #[derive(Default)]
    struct AccountBucketAcc {
        total: TokenBucket,
        models: HashMap<String, (TokenBucket, bool)>,
    }

    let mut total = TokenBucket::default();
    let mut by_account: HashMap<String, AccountBucketAcc> = HashMap::new();
    let mut model_meta_cache: HashMap<&str, (String, bool)> = HashMap::new();

    for (date_str, acc_map) in &ledger.daily_buckets {
        if let Some(ref floor) = min_date {
            if date_str.as_str() < floor.as_str() {
                continue;
            }
        }
        for (acc_key, model_map) in acc_map {
            for (model_str, bucket) in model_map {
                if bucket.is_zero() {
                    continue;
                }
                total.add_assign(bucket);
                let (base_name, is_unknown) =
                    model_meta_cache
                        .entry(model_str.as_str())
                        .or_insert_with(|| {
                            let mid = model_str.parse::<u64>().unwrap_or(0);
                            let raw_name = resolve_model_display_name(&ledger.model_names, mid);
                            (normalize_base_model_name(&raw_name), mid == 0)
                        });

                let acc_entry = match by_account.get_mut(acc_key.as_str()) {
                    Some(entry) => entry,
                    None => by_account.entry(acc_key.clone()).or_default(),
                };
                acc_entry.total.add_assign(bucket);
                match acc_entry.models.get_mut(base_name.as_str()) {
                    Some((model_bucket, unknown_flag)) => {
                        model_bucket.add_assign(bucket);
                        *unknown_flag = *unknown_flag && *is_unknown;
                    }
                    None => {
                        let mut b = TokenBucket::default();
                        b.add_assign(bucket);
                        acc_entry.models.insert(base_name.clone(), (b, *is_unknown));
                    }
                }
            }
        }
    }

    let calc_share = |part: &TokenBucket, whole: &TokenBucket| -> f64 {
        let denom = whole.actual_tokens();
        if denom > 0 {
            (part.actual_tokens() as f64 / denom as f64) * 100.0
        } else {
            let total_all = whole.total_with_cache();
            if total_all > 0 {
                (part.total_with_cache() as f64 / total_all as f64) * 100.0
            } else {
                0.0
            }
        }
    };

    let mut account_groups: Vec<AccountUsageGroup> = by_account
        .into_iter()
        .map(|(account_key, acc_entry)| {
            let acc_bucket = acc_entry.total;
            let share_pct = calc_share(&acc_bucket, &total);
            let mut models: Vec<AccountModelUsage> = acc_entry
                .models
                .into_iter()
                .map(|(model_name, (bucket, is_unknown_model))| {
                    let share_of_account_pct = calc_share(&bucket, &acc_bucket);
                    AccountModelUsage {
                        model_name,
                        bucket,
                        share_of_account_pct,
                        is_unknown_model,
                    }
                })
                .collect();
            models.sort_by(|a, b| {
                b.bucket
                    .actual_tokens()
                    .cmp(&a.bucket.actual_tokens())
                    .then_with(|| b.bucket.total_with_cache().cmp(&a.bucket.total_with_cache()))
                    .then_with(|| a.model_name.cmp(&b.model_name))
            });
            AccountUsageGroup {
                account_key,
                bucket: acc_bucket,
                share_pct,
                models,
            }
        })
        .collect();
    account_groups.sort_by(|a, b| {
        b.bucket
            .actual_tokens()
            .cmp(&a.bucket.actual_tokens())
            .then_with(|| b.bucket.total_with_cache().cmp(&a.bucket.total_with_cache()))
            .then_with(|| a.account_key.cmp(&b.account_key))
    });

    let mut recent_account_order = Vec::new();
    let mut seen_recent = HashSet::new();
    for entry in ledger.account_timeline.iter().rev() {
        let key = entry.email.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_recent.insert(key.clone()) {
            recent_account_order.push(key);
        }
    }

    UsageSummary {
        range,
        total,
        account_groups,
        recent_account_order,
        last_synced_epoch_sec: ledger.last_synced_epoch_sec,
        syncing,
        baseline_initialized: ledger.baseline_initialized,
        load_error,
    }
}

pub fn query_summary(range: UsageRange) -> UsageSummary {
    let syncing = SYNC_IN_FLIGHT.load(Ordering::SeqCst);
    let today = Local::now().date_naive();
    let path_res = ledger_file_path();
    let Ok(mut rt) = ledger_state().lock() else {
        return UsageSummary {
            range,
            total: TokenBucket::default(),
            account_groups: Vec::new(),
            recent_account_order: Vec::new(),
            last_synced_epoch_sec: 0,
            syncing,
            baseline_initialized: false,
            load_error: Some("Token 用量状态锁已损坏".to_string()),
        };
    };
    if let Ok(ref path) = path_res {
        ensure_loaded_locked(&mut rt, path);
    }
    aggregate_ledger_for_range(&rt.ledger, range, today, syncing, rt.load_error.clone())
}

pub fn start_background_sync() {
    if BG_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    STOP_REQUESTED.store(false, Ordering::SeqCst);

    let spawn_res = std::thread::Builder::new()
        .name("agykit-token-usage".into())
        .spawn(|| {
            // 延迟 800ms 启动首次扫描，避免抢占应用冷启动与主窗口首帧渲染
            wait_interruptible(Duration::from_millis(800));
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                return;
            }

            let mut first_round = true;
            loop {
                if STOP_REQUESTED.load(Ordering::SeqCst) {
                    break;
                }
                if let (Some(conv_dir), Ok(ledger_path)) =
                    (conversations_dir_path(), ledger_file_path())
                {
                    let email = detect_current_active_email();
                    match sync_conversations_in_dir(
                        &conv_dir,
                        &ledger_path,
                        email.as_deref(),
                        first_round,
                    ) {
                        Ok(changed) => {
                            if changed || first_round {
                                events::emit(AppEvent::TokenUsageUpdated);
                            }
                        }
                        Err(err) => {
                            logger::log_warn(&format!("[TokenUsage] 增量同步跳过: {}", err));
                            if first_round {
                                events::emit(AppEvent::TokenUsageUpdated);
                            }
                        }
                    }
                }
                first_round = false;

                let running = crate::modules::process::is_antigravity_running();
                let interval = if running {
                    ACTIVE_SYNC_INTERVAL
                } else {
                    IDLE_SYNC_INTERVAL
                };
                wait_interruptible(interval);
            }
        });

    if let Err(err) = spawn_res {
        BG_STARTED.store(false, Ordering::SeqCst);
        logger::log_warn(&format!("[TokenUsage] 启动后台统计线程失败: {}", err));
    }
}

fn wait_interruptible(duration: Duration) {
    let (lock, cvar) = wake_signal();
    if let Ok(mut notified) = lock.lock() {
        if !*notified && !STOP_REQUESTED.load(Ordering::SeqCst) {
            let (guard, _) = cvar
                .wait_timeout(notified, duration)
                .unwrap_or_else(|e| e.into_inner());
            notified = guard;
        }
        *notified = false;
    }
}

pub fn shutdown_background_sync() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let (lock, cvar) = wake_signal();
    if let Ok(mut notified) = lock.lock() {
        *notified = true;
        cvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::protobuf::{encode_len_delim_field, encode_string_field, encode_varint_field};

    fn make_ts(sec: u64) -> Vec<u8> {
        encode_varint_field(1, sec)
    }

    fn make_step15_meta(
        t1: Option<u64>,
        t7: Option<u64>,
        model_id: u64,
        bucket: TokenBucket,
        total_gen: u64,
    ) -> Vec<u8> {
        let mut usage = Vec::new();
        if model_id > 0 {
            usage.extend_from_slice(&encode_varint_field(1, model_id));
        }
        if bucket.uncached_in > 0 {
            usage.extend_from_slice(&encode_varint_field(2, bucket.uncached_in));
        }
        if total_gen > 0 {
            usage.extend_from_slice(&encode_varint_field(3, total_gen));
        }
        if bucket.cached_in > 0 {
            usage.extend_from_slice(&encode_varint_field(5, bucket.cached_in));
        }
        if bucket.think > 0 {
            usage.extend_from_slice(&encode_varint_field(9, bucket.think));
        }
        if bucket.out > 0 {
            usage.extend_from_slice(&encode_varint_field(10, bucket.out));
        }
        let mut meta = Vec::new();
        if let Some(s) = t1 {
            meta.extend_from_slice(&encode_len_delim_field(1, &make_ts(s)));
        }
        if let Some(s) = t7 {
            meta.extend_from_slice(&encode_len_delim_field(7, &make_ts(s)));
        }
        meta.extend_from_slice(&encode_len_delim_field(9, &usage));
        meta
    }

    fn make_gen_blob(model_id: u64, display_name: &str) -> Vec<u8> {
        let mut m1 = Vec::new();
        m1.extend_from_slice(&encode_len_delim_field(1, &vec![b'x'; 2048]));
        m1.extend_from_slice(&encode_varint_field(3, model_id));
        m1.extend_from_slice(&encode_string_field(21, display_name));
        encode_len_delim_field(1, &m1)
    }

    fn create_temp_dir(prefix: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), unique));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_step15_usage_handles_think_out_and_total_gen_fallback() {
        let tb = |uncached_in, cached_in, think, out| TokenBucket {
            uncached_in,
            cached_in,
            think,
            out,
            call_count: 1,
        };
        let meta_gemini =
            make_step15_meta(Some(100), Some(112), 1427, tb(5455, 105_203, 3097, 1251), 4348);
        let parsed = parse_step15_usage(&meta_gemini, 999).unwrap();
        assert_eq!(parsed.model_id, 1427);
        assert_eq!(parsed.uncached_in, 5455);
        assert_eq!(parsed.cached_in, 105_203);
        assert_eq!(parsed.think, 3097);
        assert_eq!(parsed.out, 1251);
        assert_eq!(parsed.timestamp_sec, 112);

        let meta_claude =
            make_step15_meta(Some(200), None, 1401, tb(3971, 149_344, 0, 3660), 3660);
        let parsed_c = parse_step15_usage(&meta_claude, 999).unwrap();
        assert_eq!(parsed_c.think, 0);
        assert_eq!(parsed_c.out, 3660);
        assert_eq!(parsed_c.timestamp_sec, 200);

        let meta_legacy = make_step15_meta(None, None, 1525, tb(100, 0, 0, 0), 250);
        let parsed_l = parse_step15_usage(&meta_legacy, 777).unwrap();
        assert_eq!(parsed_l.think, 0);
        assert_eq!(parsed_l.out, 250);
        assert_eq!(parsed_l.timestamp_sec, 777);

        let meta_zero = make_step15_meta(Some(300), Some(301), 1525, tb(0, 0, 0, 0), 0);
        assert!(parse_step15_usage(&meta_zero, 0).is_none());
    }

    #[test]
    fn extract_model_name_skips_large_prompt_field() {
        let blob = make_gen_blob(1427, "Gemini 4 Carbon (High)");
        assert_eq!(
            extract_model_name_from_gen_blob(&blob),
            Some((1427, "Gemini 4 Carbon (High)".to_string()))
        );
    }

    #[test]
    fn scan_db_only_counts_status_done_and_holds_cursor_at_inflight_step() {
        let dir = create_temp_dir("token_usage_scan");
        let db_path = dir.join("conv-1.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, status INTEGER NOT NULL, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let now = 1_800_000_000u64;
        let tb = |uncached_in, cached_in, think, out| TokenBucket {
            uncached_in,
            cached_in,
            think,
            out,
            call_count: 1,
        };
        let m1 = make_step15_meta(
            Some(now - 20),
            Some(now - 10),
            1427,
            tb(1000, 5000, 200, 300),
            500,
        );
        let m2_inflight = make_step15_meta(Some(now - 5), None, 1427, tb(800, 6000, 0, 0), 0);
        let m3_error = make_step15_meta(Some(now - 30), Some(now - 29), 1427, tb(0, 0, 0, 0), 0);

        conn.execute(
            "INSERT INTO steps VALUES (1, 15, 4, ?1)",
            rusqlite::params![m3_error],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps VALUES (2, 15, 3, ?1)",
            rusqlite::params![m1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps VALUES (5, 15, 2, ?1)",
            rusqlite::params![m2_inflight],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata VALUES (0, ?1)",
            rusqlite::params![make_gen_blob(1427, "Gemini 4 Carbon (High)")],
        )
        .unwrap();

        let r1 = scan_single_conversation_db(&db_path, -1, &HashSet::new(), &HashSet::new(), now)
            .unwrap();
        assert_eq!(r1.new_steps.len(), 1);
        assert_eq!(r1.new_last_idx, 2);
        assert!(r1.hit_inflight_step);
        assert_eq!(
            r1.resolved_models.get(&1427).map(String::as_str),
            Some("Gemini 4 Carbon (High)")
        );

        let known: HashSet<u64> = [1427].into_iter().collect();
        let r2 =
            scan_single_conversation_db(&db_path, r1.new_last_idx, &known, &HashSet::new(), now)
                .unwrap();
        assert!(r2.new_steps.is_empty());
        assert_eq!(r2.new_last_idx, 2);
        assert!(r2.hit_inflight_step);

        let m2_done =
            make_step15_meta(Some(now - 5), Some(now), 1427, tb(800, 6000, 120, 180), 300);
        conn.execute(
            "UPDATE steps SET status = 3, metadata = ?1 WHERE idx = 5",
            rusqlite::params![m2_done],
        )
        .unwrap();
        drop(conn);

        let r3 =
            scan_single_conversation_db(&db_path, r1.new_last_idx, &known, &HashSet::new(), now)
                .unwrap();
        assert_eq!(r3.new_steps.len(), 1);
        assert_eq!(r3.new_steps[0].out, 180);
        assert_eq!(r3.new_last_idx, 5);
        assert!(!r3.hit_inflight_step);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_attribution_handles_history_explicit_switch_and_offline_gap() {
        let mut ledger = TokenUsageLedger::default();
        assert!(apply_observed_email(&mut ledger, "Alpha@Gmail.com", 1000, true));
        assert!(apply_observed_email(&mut ledger, "beta@gmail.com", 1100, true));
        assert!(apply_observed_email(
            &mut ledger,
            "gamma@gmail.com",
            1500,
            false
        ));

        assert_eq!(
            resolve_account_for_timestamp(&ledger.account_timeline, 999),
            ""
        );
        assert_eq!(
            resolve_account_for_timestamp(&ledger.account_timeline, 1050),
            "alpha@gmail.com"
        );
        assert_eq!(
            resolve_account_for_timestamp(&ledger.account_timeline, 1100),
            "beta@gmail.com"
        );
        assert_eq!(
            resolve_account_for_timestamp(&ledger.account_timeline, 1300),
            ""
        );
        assert_eq!(
            resolve_account_for_timestamp(&ledger.account_timeline, 1500),
            "gamma@gmail.com"
        );
    }

    #[test]
    fn normalize_base_model_name_strips_thinking_depth_suffixes_only() {
        assert_eq!(
            normalize_base_model_name("Gemini 4 Carbon (High)"),
            "Gemini 4 Carbon"
        );
        assert_eq!(
            normalize_base_model_name("Gemini 4 Neon (XHigh)"),
            "Gemini 4 Neon"
        );
        assert_eq!(
            normalize_base_model_name("Claude Opus 5.5 (Medium)"),
            "Claude Opus 5.5"
        );
        assert_eq!(
            normalize_base_model_name("Gemini 3.8 Flash (Low)"),
            "Gemini 3.8 Flash"
        );
        assert_eq!(
            normalize_base_model_name("Claude Sonnet 4.5 (Thinking)"),
            "Claude Sonnet 4.5"
        );
        assert_eq!(
            normalize_base_model_name("Gemini 3.8 Flash"),
            "Gemini 3.8 Flash"
        );
        assert_eq!(normalize_base_model_name("模型 #1525"), "模型 #1525");
        assert_eq!(
            normalize_base_model_name("GPT-4o (Preview)"),
            "GPT-4o (Preview)"
        );
    }

    #[test]
    fn aggregate_ledger_filters_ranges_and_groups_base_models_per_account() {
        let mut ledger = TokenUsageLedger {
            baseline_initialized: true,
            ..Default::default()
        };
        ledger
            .model_names
            .insert(1427, "Gemini 4 Carbon (High)".to_string());
        ledger
            .model_names
            .insert(1426, "Gemini 4 Carbon (Medium)".to_string());
        ledger
            .model_names
            .insert(1401, "Claude Opus 5.5 (Medium)".to_string());

        let today = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let add = |l: &mut TokenUsageLedger,
                   date: &str,
                   acc: &str,
                   mid: u64,
                   u: u64,
                   c: u64,
                   t: u64,
                   o: u64| {
            add_step_to_ledger(
                l,
                &ParsedStepUsage {
                    model_id: mid,
                    uncached_in: u,
                    cached_in: c,
                    think: t,
                    out: o,
                    timestamp_sec: 1,
                },
                acc,
                date.to_string(),
            );
        };
        add(
            &mut ledger,
            "2026-12-07",
            "a@gmail.com",
            1427,
            1000,
            9000,
            300,
            200,
        );
        add(
            &mut ledger,
            "2026-12-07",
            "a@gmail.com",
            1426,
            500,
            1000,
            100,
            100,
        );
        add(
            &mut ledger,
            "2026-12-02",
            "b@gmail.com",
            1401,
            2000,
            2000,
            0,
            500,
        );
        add(&mut ledger, "2026-11-17", "", 1427, 4000, 0, 100, 100);
        add(&mut ledger, "2026-10-08", "", 1525, 10_000, 0, 0, 1000);

        let s_today = aggregate_ledger_for_range(&ledger, UsageRange::Today, today, false, None);
        assert_eq!(s_today.total.actual_tokens(), 2200);
        assert_eq!(s_today.total.cached_in, 10_000);
        assert_eq!(s_today.account_groups.len(), 1);
        assert_eq!(s_today.account_groups[0].models.len(), 1);
        assert_eq!(
            s_today.account_groups[0].models[0].model_name,
            "Gemini 4 Carbon"
        );
        assert_eq!(s_today.account_groups[0].models[0].bucket.call_count, 2);

        let s_7 = aggregate_ledger_for_range(&ledger, UsageRange::Last7Days, today, false, None);
        assert_eq!(s_7.total.actual_tokens(), 4700);
        assert_eq!(s_7.account_groups[0].account_key, "b@gmail.com");
        assert_eq!(
            s_7.account_groups[0].models[0].model_name,
            "Claude Opus 5.5"
        );

        let s_30 = aggregate_ledger_for_range(&ledger, UsageRange::Last30Days, today, false, None);
        assert_eq!(s_30.total.actual_tokens(), 8900);

        let s_all = aggregate_ledger_for_range(&ledger, UsageRange::All, today, false, None);
        assert_eq!(s_all.total.actual_tokens(), 19_900);
        assert_eq!(s_all.account_groups[0].account_key, "");
        assert_eq!(s_all.account_groups[0].models[0].model_name, "模型 #1525");
        assert_eq!(
            s_all.account_groups[0].models[1].model_name,
            "Gemini 4 Carbon"
        );
    }

    #[test]
    fn corrupted_ledger_triggers_error_without_overwriting_disk() {
        let dir = create_temp_dir("token_usage_corrupt");
        let path = dir.join("token_usage.json");
        fs::write(&path, "{broken json!!!").unwrap();

        let err = load_ledger_from_path(&path).unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{broken json!!!");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn clear_usage_resets_buckets_prevents_old_step_recount_and_counts_new_steps() {
        let dir = create_temp_dir("token_usage_clear");
        let conv_dir = dir.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let ledger_path = dir.join("token_usage.json");
        let db_path = conv_dir.join("conv-clear-1.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, status INTEGER NOT NULL, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let now = now_epoch_sec().max(1_800_000_000);
        let tb = |uncached_in, cached_in, think, out| TokenBucket {
            uncached_in,
            cached_in,
            think,
            out,
            call_count: 1,
        };
        let old_step = make_step15_meta(
            Some(now - 20),
            Some(now - 10),
            1427,
            tb(1000, 5000, 200, 300),
            500,
        );
        conn.execute(
            "INSERT INTO steps VALUES (2, 15, 3, ?1)",
            rusqlite::params![old_step],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata VALUES (0, ?1)",
            rusqlite::params![make_gen_blob(1427, "Gemini 4 Carbon (High)")],
        )
        .unwrap();
        drop(conn);

        let state = Mutex::new(LedgerRuntime::default());
        // 预先构建已有非零账本（含多条历史账号时间线），模拟真实使用一段时间后的清空操作
        {
            let mut rt = state.lock().unwrap();
            rt.loaded = true;
            rt.ledger.baseline_initialized = true;
            apply_observed_email(&mut rt.ledger, "legacy@gmail.com", now - 200, true);
            apply_observed_email(&mut rt.ledger, "alpha@gmail.com", now - 100, true);
        }
        assert!(sync_conversations_with_state(
            &state,
            &conv_dir,
            &ledger_path,
            Some("alpha@gmail.com"),
            false,
            true,
        )
        .unwrap());

        let today = Local::now().date_naive();
        {
            let rt = state.lock().unwrap();
            let pre_all =
                aggregate_ledger_for_range(&rt.ledger, UsageRange::All, today, false, None);
            assert_eq!(pre_all.total.actual_tokens(), 1500);
            assert_eq!(pre_all.total.cached_in, 5000);
        }

        // 1. 执行清空：各周期均归零，保留 cursors 与 model_names，时间线仅保留最后一条活跃账号
        clear_usage_with_state(
            &state,
            Some(&conv_dir),
            &ledger_path,
            Some("alpha@gmail.com"),
        )
        .unwrap();
        {
            let rt = state.lock().unwrap();
            for range in [
                UsageRange::Today,
                UsageRange::Last7Days,
                UsageRange::Last30Days,
                UsageRange::All,
            ] {
                let sum = aggregate_ledger_for_range(&rt.ledger, range, today, false, None);
                assert_eq!(sum.total.actual_tokens(), 0);
                assert_eq!(sum.total.total_with_cache(), 0);
                assert_eq!(sum.total.call_count, 0);
                assert!(sum.account_groups.is_empty());
            }
            assert_eq!(rt.ledger.account_timeline.len(), 1);
            assert_eq!(rt.ledger.account_timeline[0].email, "alpha@gmail.com");
            assert_eq!(
                rt.ledger
                    .cursors
                    .get("conv-clear-1")
                    .map(|c| c.last_idx),
                Some(2)
            );
            assert!(rt.ledger.model_names.contains_key(&1427));
        }

        // 校验落盘后的 JSON 重新加载同样为零且保留游标
        let disk_ledger = load_ledger_from_path(&ledger_path).unwrap();
        assert!(disk_ledger.daily_buckets.is_empty());
        assert_eq!(
            disk_ledger.cursors.get("conv-clear-1").map(|c| c.last_idx),
            Some(2)
        );

        // 2. 紧接着再次同步已有会话：不重算历史 idx=2，所有统计保持为 0
        let resync_changed = sync_conversations_with_state(
            &state,
            &conv_dir,
            &ledger_path,
            Some("alpha@gmail.com"),
            false,
            true,
        )
        .unwrap();
        assert!(!resync_changed);
        {
            let rt = state.lock().unwrap();
            let after_resync =
                aggregate_ledger_for_range(&rt.ledger, UsageRange::All, today, false, None);
            assert_eq!(after_resync.total.actual_tokens(), 0);
            assert_eq!(after_resync.total.call_count, 0);
        }

        // 3. 在同一会话追加新步骤 idx=5：仅统计 idx=5 新增用量，且正确复用模型展示名与当前活跃账号归属
        std::thread::sleep(Duration::from_millis(20));
        let conn2 = Connection::open(&db_path).unwrap();
        let new_ts = now_epoch_sec().max(now) + 5;
        let new_step = make_step15_meta(
            Some(new_ts - 2),
            Some(new_ts),
            1427,
            tb(400, 1200, 50, 150),
            200,
        );
        conn2
            .execute(
                "INSERT INTO steps VALUES (5, 15, 3, ?1)",
                rusqlite::params![new_step],
            )
            .unwrap();
        drop(conn2);

        let inc_changed = sync_conversations_with_state(
            &state,
            &conv_dir,
            &ledger_path,
            Some("alpha@gmail.com"),
            false,
            true,
        )
        .unwrap();
        assert!(inc_changed);
        {
            let rt = state.lock().unwrap();
            let post_inc =
                aggregate_ledger_for_range(&rt.ledger, UsageRange::All, today, false, None);
            assert_eq!(post_inc.total.actual_tokens(), 600);
            assert_eq!(post_inc.total.cached_in, 1200);
            assert_eq!(post_inc.total.call_count, 1);
            assert_eq!(post_inc.account_groups.len(), 1);
            assert_eq!(post_inc.account_groups[0].account_key, "alpha@gmail.com");
            assert_eq!(
                post_inc.account_groups[0].models[0].model_name,
                "Gemini 4 Carbon"
            );
        }

        let _ = fs::remove_dir_all(dir);
    }
}
