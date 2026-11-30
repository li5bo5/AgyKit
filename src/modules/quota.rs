use crate::models::{QuotaData, TokenData};
use crate::modules;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

const CLOUD_CODE_DAILY_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
const CLOUD_CODE_PROD_BASE_URL: &str = "https://cloudcode-pa.googleapis.com";
const LOAD_CODE_ASSIST_PATH: &str = "v1internal:loadCodeAssist";
const FETCH_AVAILABLE_MODELS_PATH: &str = "v1internal:fetchAvailableModels";

/// 冷账号单点手动刷新冷却时间（秒）：同一冷账号 3 分钟内不可重复请求云端
pub const COLD_ACCOUNT_REFRESH_COOLDOWN_SECS: u64 = 180;
/// 触发 429 / 401 后的全局云端冷号刷新熔断时间（秒）
pub const RATE_LIMIT_CIRCUIT_BREAKER_SECS: u64 = 600;

static SINGLE_COLD_REFRESH_SEMAPHORE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(1));
static ACCOUNT_REFRESH_COOLDOWN: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static GLOBAL_RATE_LIMIT_UNTIL: std::sync::LazyLock<
    std::sync::Mutex<Option<(std::time::Instant, String)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// 账号健康状态 3 枚举（全链路单一事实源：Slint 主界面 / 底栏胶囊 / `/account` / Telegram）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountHealthState {
    Active,
    Dormant,
    Abnormal,
}

impl AccountHealthState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "活跃中",
            Self::Dormant => "休眠中",
            Self::Abnormal => "异常",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Dormant => "dormant",
            Self::Abnormal => "abnormal",
        }
    }
}

/// 额度窗口类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketKind {
    FiveHour,
    Weekly,
}

/// 视图投影层计算出的单个额度桶展示状态（绝不覆写磁盘原始百分比与 reset_time）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketProjection {
    pub percentage: i32,
    pub is_reset: bool,
    pub countdown_text: String,
    pub inline_summary: String,
}

/// 统一判断账号是否处于异常态
pub fn is_account_abnormal(account: &crate::models::Account) -> bool {
    account.disabled
        || account.pending_oauth
        || account.quota.as_ref().is_some_and(|q| q.is_forbidden)
        || account.quota_error.as_ref().is_some_and(|e| {
            matches!(
                e.reason.as_deref(),
                Some("VALIDATION_REQUIRED")
                    | Some("UNSUPPORTED_REGION")
                    | Some("invalid_grant")
                    | Some("SUBSCRIPTION_REQUIRED")
            ) || e.code == Some(401)
                || e.code == Some(403)
        })
}

/// 解析账号统一的 3 态健康枚举
pub fn resolve_account_health_state(
    account: &crate::models::Account,
    is_current: bool,
) -> AccountHealthState {
    if is_account_abnormal(account) {
        AccountHealthState::Abnormal
    } else if is_current {
        AccountHealthState::Active
    } else {
        AccountHealthState::Dormant
    }
}

/// 将单桶剩余额度与官方预计重置时间投影为展示结构（跨过 reset_time 零网络请求自动标“已重置”）
pub fn project_bucket(
    kind: BucketKind,
    slot: &crate::models::quota::ModelQuota,
    now_ts: i64,
) -> BucketProjection {
    let prefix = match kind {
        BucketKind::FiveHour => "5h",
        BucketKind::Weekly => "Week",
    };
    let reset_ts = chrono::DateTime::parse_from_rfc3339(slot.reset_time.trim())
        .ok()
        .map(|dt| dt.timestamp());

    if let Some(ts) = reset_ts {
        if now_ts >= ts {
            return BucketProjection {
                percentage: 100,
                is_reset: true,
                countdown_text: "已重置".to_string(),
                inline_summary: format!("{} 已重置", prefix),
            };
        }
        let remain = (ts - now_ts).max(0);
        let countdown_text = format_duration_for_bucket(kind, remain);
        let pct = slot.percentage.clamp(0, 100);
        return BucketProjection {
            percentage: pct,
            is_reset: false,
            inline_summary: format!("{} {}% ({})", prefix, pct, countdown_text),
            countdown_text,
        };
    }

    let pct = slot.percentage.clamp(0, 100);
    BucketProjection {
        percentage: pct,
        is_reset: false,
        countdown_text: String::new(),
        inline_summary: format!("{} {}%", prefix, pct),
    }
}

/// 格式化剩余重置时间：
/// - 5h：`4h23min`（不足 1 小时显示 `23min`）
/// - Week：≥ 1 天显示 `3d5h`，< 1 天显示 `15h53min`（不足 1 小时显示 `53min`）
pub fn format_duration_for_bucket(kind: BucketKind, remain_secs: i64) -> String {
    let secs = remain_secs.max(0);
    match kind {
        BucketKind::Weekly if secs >= 86_400 => {
            let days = secs / 86_400;
            let hours = (secs % 86_400) / 3600;
            format!("{}d{}h", days, hours)
        }
        BucketKind::FiveHour | BucketKind::Weekly => {
            let hours = secs / 3600;
            let mins = (secs % 3600) / 60;
            if hours > 0 {
                format!("{}h{}min", hours, mins)
            } else {
                format!("{}min", mins.max(1))
            }
        }
    }
}

/// 检查某冷账号是否应跳过手动云端查询：
/// 仅当账号无异常、已有配额缓存，且所有有效 5h 桶与 Weekly 桶均已为 100%（或已跨过重置时间）时跳过，
/// 避免 5h 满额但 Weekly 为 0% 时误跳过，同时遵守“满额不发起无意义云端查询”的极低风控要求。
pub fn should_skip_cold_quota_refresh(
    account: &crate::models::Account,
    now_ts: i64,
) -> Option<String> {
    if is_account_abnormal(account) || account.quota_error.is_some() {
        return None;
    }
    let quota = account.quota.as_ref()?;
    let display = extract_display_quotas(quota);
    let slots = [
        (BucketKind::FiveHour, display.gemini_5h.as_ref()),
        (BucketKind::Weekly, display.gemini_weekly.as_ref()),
        (BucketKind::FiveHour, display.claude_5h.as_ref()),
        (BucketKind::Weekly, display.claude_weekly.as_ref()),
    ];
    let mut existing_count = 0usize;
    for (kind, slot_opt) in slots {
        let Some(slot) = slot_opt else {
            continue;
        };
        existing_count += 1;
        let proj = project_bucket(kind, slot, now_ts);
        if !proj.is_reset && proj.percentage < 100 {
            return None;
        }
    }
    if existing_count == 0 {
        return None;
    }
    Some("当前账号所有 5h 与周额度均为 100% 或已重置，已按极低风控策略跳过云端查询".to_string())
}

/// 自动切号触发时检测到的实际耗尽模型组
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExhaustedQuotaTarget {
    Gemini,
    Claude,
    Both,
}

impl ExhaustedQuotaTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini",
            Self::Claude => "Claude",
            Self::Both => "Gemini+Claude",
        }
    }
}

/// 自动切号优选候选结果（附带可读决策原因，供日志与 Telegram 通知展示）
#[derive(Debug, Clone)]
pub struct AutoRotateSelection {
    pub account: crate::models::Account,
    pub target: ExhaustedQuotaTarget,
    pub reason: String,
}

/// 检测当前账号在指定自动切号模式下是否触发归零，并返回实际耗尽的目标模型组：
/// - `gemini`：仅检测 Gemini 组（5h 或 Weekly 任一未重置且 <= 0%）
/// - `claude`：仅检测 Claude 组（5h 或 Weekly 任一未重置且 <= 0%）
/// - `both`：Gemini 或 Claude 任一组归零即触发，并精准锁定已归零的那一组（或双组）
pub fn detect_exhausted_target_for_mode(
    quota: &QuotaData,
    mode: &str,
    now_ts: i64,
) -> Option<ExhaustedQuotaTarget> {
    let normalized = mode.trim().to_ascii_lowercase();
    if normalized == "off" || normalized.is_empty() {
        return None;
    }
    let d = extract_display_quotas(quota);
    let group_zero = |h5: Option<&crate::models::quota::ModelQuota>,
                      wk: Option<&crate::models::quota::ModelQuota>|
     -> bool {
        let h5_zero = h5.is_some_and(|s| {
            let p = project_bucket(BucketKind::FiveHour, s, now_ts);
            !p.is_reset && p.percentage <= 0
        });
        let wk_zero = wk.is_some_and(|s| {
            let p = project_bucket(BucketKind::Weekly, s, now_ts);
            !p.is_reset && p.percentage <= 0
        });
        h5_zero || wk_zero
    };

    let gemini_zero = group_zero(d.gemini_5h.as_ref(), d.gemini_weekly.as_ref());
    let claude_zero = group_zero(d.claude_5h.as_ref(), d.claude_weekly.as_ref());
    match normalized.as_str() {
        "gemini" => gemini_zero.then_some(ExhaustedQuotaTarget::Gemini),
        "claude" => claude_zero.then_some(ExhaustedQuotaTarget::Claude),
        "both" => match (gemini_zero, claude_zero) {
            (true, true) => Some(ExhaustedQuotaTarget::Both),
            (true, false) => Some(ExhaustedQuotaTarget::Gemini),
            (false, true) => Some(ExhaustedQuotaTarget::Claude),
            (false, false) => None,
        },
        _ => None,
    }
}

fn group_has_real_available_quota(
    h5: Option<&crate::models::quota::ModelQuota>,
    wk: Option<&crate::models::quota::ModelQuota>,
    now_ts: i64,
) -> bool {
    if h5.is_none() && wk.is_none() {
        return false;
    }
    let h5_ok = h5.is_none_or(|s| project_bucket(BucketKind::FiveHour, s, now_ts).percentage > 0);
    let wk_ok = wk.is_none_or(|s| project_bucket(BucketKind::Weekly, s, now_ts).percentage > 0);
    h5_ok && wk_ok
}

fn active_weekly_remain_secs(
    wk: Option<&crate::models::quota::ModelQuota>,
    now_ts: i64,
) -> Option<i64> {
    let slot = wk?;
    let reset_ts = chrono::DateTime::parse_from_rfc3339(slot.reset_time.trim())
        .ok()
        .map(|dt| dt.timestamp())?;
    (reset_ts > now_ts).then_some(reset_ts - now_ts)
}

/// 从账号池中按新策略挑选最优自动切号目标：
/// 1. 严格锁定满血池（双重校验：云端真实档位为 Ultra/Pro 且面板标签为 Ultra/Pro/Pixel，永远跳过 Edu/Free 及无配额缓存空号）；
/// 2. 目标耗尽模型组必须存在真实分桶且 5h/Weekly 均 > 0%（含已过点自动恢复的冷号）；
/// 3. 排序防浪费优先：已开启 Weekly 倒计时且距周重置越近的号越优先；全新满额未走表或同分钟重置的号严格按主窗口卡片顺序从前到后选用。
pub fn select_best_auto_rotate_candidate(
    accounts: &[crate::models::Account],
    current_id: &str,
    target: ExhaustedQuotaTarget,
    now_ts: i64,
) -> Option<AutoRotateSelection> {
    let label_states = resolve_account_label_states(accounts);

    let mut best: Option<((u8, u8, i64, usize), AutoRotateSelection)> = None;

    for (card_idx, acc) in accounts.iter().enumerate() {
        if acc.id == current_id || !acc.enabled || is_account_abnormal(acc) {
            continue;
        }
        let Some(ref quota) = acc.quota else {
            continue;
        };
        let Some(label_state) = label_states.get(&acc.id) else {
            continue;
        };
        // 严格锁定满血池：云端真实档位与面板展示标签双重校验，永远跳过 Edu / Free
        let is_full_paid_tier = matches!(label_state.actual_tier, "Ultra" | "Pro")
            && matches!(
                label_state.display_label.as_str(),
                "Ultra" | "Pro" | "Pixel"
            );
        if !is_full_paid_tier {
            continue;
        }

        let d = extract_display_quotas(quota);
        let g_avail =
            group_has_real_available_quota(d.gemini_5h.as_ref(), d.gemini_weekly.as_ref(), now_ts);
        let c_avail =
            group_has_real_available_quota(d.claude_5h.as_ref(), d.claude_weekly.as_ref(), now_ts);
        let g_wk_remain = active_weekly_remain_secs(d.gemini_weekly.as_ref(), now_ts);
        let c_wk_remain = active_weekly_remain_secs(d.claude_weekly.as_ref(), now_ts);

        let (group_tier, remain_secs, matched_desc) = match target {
            ExhaustedQuotaTarget::Gemini => {
                if !g_avail {
                    continue;
                }
                (0u8, g_wk_remain, "Gemini")
            }
            ExhaustedQuotaTarget::Claude => {
                if !c_avail {
                    continue;
                }
                (0u8, c_wk_remain, "Claude")
            }
            ExhaustedQuotaTarget::Both => {
                if g_avail && c_avail {
                    let sooner = match (g_wk_remain, c_wk_remain) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    (0u8, sooner, "Gemini+Claude")
                } else if g_avail {
                    (1u8, g_wk_remain, "Gemini")
                } else if c_avail {
                    (1u8, c_wk_remain, "Claude")
                } else {
                    continue;
                }
            }
        };

        // 已开启周倒计时的号（urgency=0）优先于未开表/刚重置的全新满额号（urgency=1）
        let (urgency, remain_min_bucket, reason) = match remain_secs {
            Some(secs) => (
                0u8,
                secs / 60,
                format!(
                    "{} 有余量 · 周重置剩余 {}",
                    matched_desc,
                    format_duration_for_bucket(BucketKind::Weekly, secs)
                ),
            ),
            None => (
                1u8,
                i64::MAX,
                format!("{} 满额可用 · 卡片顺位 #{}", matched_desc, card_idx + 1),
            ),
        };

        let key = (group_tier, urgency, remain_min_bucket, card_idx);
        let should_replace = best.as_ref().is_none_or(|(best_key, _)| key < *best_key);
        if should_replace {
            best = Some((
                key,
                AutoRotateSelection {
                    account: acc.clone(),
                    target,
                    reason,
                },
            ));
        }
    }

    best.map(|(_, sel)| sel)
}

/// 检查全局 429/401 熔断状态
pub fn check_global_rate_limit_breaker() -> Result<(), String> {
    let Ok(mut guard) = GLOBAL_RATE_LIMIT_UNTIL.lock() else {
        return Ok(());
    };
    if let Some((until, reason)) = guard.clone() {
        let now = std::time::Instant::now();
        if now < until {
            let remain = until.saturating_duration_since(now).as_secs().max(1);
            return Err(format!(
                "已触发风控熔断（{}），{} 秒内暂停冷账号云端查询",
                reason, remain
            ));
        }
        *guard = None;
    }
    Ok(())
}

/// 触发全局 429/401 熔断（冷却 10 分钟并记录告警）
pub fn trip_global_rate_limit_breaker(reason: impl Into<String>) {
    let reason = reason.into();
    let until =
        std::time::Instant::now() + std::time::Duration::from_secs(RATE_LIMIT_CIRCUIT_BREAKER_SECS);
    if let Ok(mut guard) = GLOBAL_RATE_LIMIT_UNTIL.lock() {
        *guard = Some((until, reason.clone()));
    }
    crate::modules::logger::log_warn(&format!(
        "[Quota] 触发全局冷号查询熔断 ({}s): {}",
        RATE_LIMIT_CIRCUIT_BREAKER_SECS, reason
    ));
}

/// 检查单个冷账号 3 分钟冷却限制，返回剩余冷却秒数
pub fn check_cold_account_cooldown(account_id: &str) -> Result<(), u64> {
    let Ok(guard) = ACCOUNT_REFRESH_COOLDOWN.lock() else {
        return Ok(());
    };
    if let Some(last) = guard.get(account_id) {
        let elapsed = last.elapsed().as_secs();
        if elapsed < COLD_ACCOUNT_REFRESH_COOLDOWN_SECS {
            return Err(COLD_ACCOUNT_REFRESH_COOLDOWN_SECS - elapsed);
        }
    }
    Ok(())
}

/// 记录单个冷账号刚完成一次云端刷新
pub fn mark_cold_account_refreshed(account_id: &str) {
    if let Ok(mut guard) = ACCOUNT_REFRESH_COOLDOWN.lock() {
        guard.insert(account_id.to_string(), std::time::Instant::now());
    }
}

/// 获取全局单点冷账号刷新的串行 1 并发许可
pub async fn acquire_single_cold_refresh_permit(
) -> Result<tokio::sync::SemaphorePermit<'static>, String> {
    SINGLE_COLD_REFRESH_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| "单点刷新串行通道已关闭".to_string())
}

const API_CACHE_DIR: &str = "cache/quota_api_v1_desktop";
const API_CACHE_VERSION: u8 = 2;
const API_CACHE_TTL_MS: i64 = 60_000;
const DEFAULT_CLOUD_CODE_IDE_VERSION: &str = "2.25.0";
const DEFAULT_CLOUD_CODE_CL: &str = "1003475615";
const LOAD_CODE_ASSIST_UA_OS: &str = "windows";
const DEFAULT_LOAD_CODE_ASSIST_UA_ARCH: &str = "amd64";
const DEFAULT_GOOGLE_API_NODEJS_CLIENT_VERSION: &str = "10.3.0";
const DEFAULT_X_GOOG_API_CLIENT_NODE_VERSION: &str = "22.21.1";

#[derive(Debug, Clone, Default)]
pub struct QuotaCloudCodeContext {
    pub preferred_project_id: Option<String>,
    pub is_gcp_tos: bool,
}

impl QuotaCloudCodeContext {
    pub fn from_token(token: &TokenData) -> Self {
        Self {
            preferred_project_id: valid_cloud_code_project_id(token.project_id.as_deref())
                .map(str::to_string),
            is_gcp_tos: token.is_gcp_tos.unwrap_or(false),
        }
    }
}

fn valid_cloud_code_project_id(project_id: Option<&str>) -> Option<&str> {
    project_id
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "aicode-consumers")
}

fn parse_semver_tuple(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn resolve_cloud_code_version(detected_version: &str) -> String {
    let version = detected_version.trim();
    match (
        parse_semver_tuple(version),
        parse_semver_tuple(DEFAULT_CLOUD_CODE_IDE_VERSION),
    ) {
        (Some(detected), Some(minimum)) if detected >= minimum => version.to_string(),
        _ => DEFAULT_CLOUD_CODE_IDE_VERSION.to_string(),
    }
}

fn resolve_installed_antigravity_root() -> Option<std::path::PathBuf> {
    crate::modules::process::resolve_antigravity_exe()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
}

fn official_antigravity_version_for_cloud_code() -> String {
    let detected = resolve_installed_antigravity_root()
        .and_then(|root| read_json_version_field(&root.join("resources").join("app").join("package.json")))
        .unwrap_or_default();
    resolve_cloud_code_version(&detected)
}

fn load_code_assist_user_agent_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => DEFAULT_LOAD_CODE_ASSIST_UA_ARCH,
    }
}

fn read_json_version_field(path: &std::path::Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&content).ok()?;
    value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn google_api_nodejs_client_version_for_load_code_assist() -> String {
    if let Some(root) = resolve_installed_antigravity_root() {
        let candidates = [
            root.join("resources")
                .join("app")
                .join("node_modules")
                .join("google-auth-library")
                .join("package.json"),
            root.join("node_modules")
                .join("google-auth-library")
                .join("package.json"),
        ];

        for candidate in candidates {
            if let Some(version) = read_json_version_field(&candidate) {
                return version;
            }
        }
    }

    DEFAULT_GOOGLE_API_NODEJS_CLIENT_VERSION.to_string()
}

fn build_load_code_assist_user_agent() -> String {
    let ide_version = official_antigravity_version_for_cloud_code();
    let arch = load_code_assist_user_agent_arch();
    let google_client_version = google_api_nodejs_client_version_for_load_code_assist();
    format!(
        "antigravity/{} {}/{} google-api-nodejs-client/{}",
        ide_version, LOAD_CODE_ASSIST_UA_OS, arch, google_client_version
    )
}

pub(crate) fn build_cloud_code_user_agent() -> String {
    let ide_version = official_antigravity_version_for_cloud_code();
    let arch = load_code_assist_user_agent_arch();
    format!(
        "antigravity/{} (aidev_client; os_type={}; arch={}; cl={})",
        ide_version, LOAD_CODE_ASSIST_UA_OS, arch, DEFAULT_CLOUD_CODE_CL
    )
}

fn load_code_assist_x_goog_api_client() -> String {
    format!("gl-node/{}", DEFAULT_X_GOOG_API_CLIENT_NODE_VERSION)
}

fn cloud_code_platform_name() -> &'static str {
    match load_code_assist_user_agent_arch() {
        "amd64" => "WINDOWS_AMD64",
        _ => "PLATFORM_UNSPECIFIED",
    }
}

fn build_cloud_code_metadata(duet_project: Option<&str>) -> Value {
    let ide_version = official_antigravity_version_for_cloud_code();
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "ideName".to_string(),
        Value::String("antigravity".to_string()),
    );
    metadata.insert(
        "ideType".to_string(),
        Value::String("ANTIGRAVITY".to_string()),
    );
    metadata.insert("ideVersion".to_string(), Value::String(ide_version.clone()));
    metadata.insert("pluginVersion".to_string(), Value::String(ide_version));
    metadata.insert(
        "platform".to_string(),
        Value::String(cloud_code_platform_name().to_string()),
    );
    metadata.insert(
        "updateChannel".to_string(),
        Value::String("stable".to_string()),
    );
    metadata.insert(
        "pluginType".to_string(),
        Value::String("GEMINI".to_string()),
    );
    if let Some(project) = duet_project
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        metadata.insert(
            "duetProject".to_string(),
            Value::String(project.to_string()),
        );
    }
    Value::Object(metadata)
}

pub(crate) fn resolve_cloud_code_base_url(ctx: &QuotaCloudCodeContext) -> String {
    if ctx.is_gcp_tos && valid_cloud_code_project_id(ctx.preferred_project_id.as_deref()).is_some()
    {
        return CLOUD_CODE_PROD_BASE_URL.to_string();
    }
    CLOUD_CODE_DAILY_BASE_URL.to_string()
}

fn header_value(headers: &reqwest::header::HeaderMap, name: reqwest::header::HeaderName) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("-")
        .to_string()
}

fn log_subscription_tier_result(email: &str, subscription_tier: Option<&String>, reason: &str) {
    if let Some(tier) = subscription_tier {
        crate::modules::logger::log_info(&format!("📊 [{}] 订阅识别成功: {}", email, tier));
    } else {
        crate::modules::logger::log_warn(&format!(
            "⚠️ [{}] 订阅识别失败: UNKNOWN ({})",
            email, reason
        ));
    }
}

fn hash_email(email: &str) -> String {
    let normalized = email.trim().to_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn api_cache_path(source: &str, email: &str) -> Result<PathBuf, String> {
    let data_dir = modules::data_paths::get_data_dir()?;
    let dir = data_dir.join(API_CACHE_DIR).join(source);
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create quota api cache dir: {}", e))?;
    }
    Ok(dir.join(format!("{}.json", hash_email(email))))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaApiCacheRecord {
    version: u8,
    source: String,
    email: String,
    project_id: Option<String>,
    updated_at: i64,
    payload: serde_json::Value,
}

fn read_api_cache(source: &str, email: &str) -> Option<QuotaApiCacheRecord> {
    let path = api_cache_path(source, email).ok()?;
    let content = fs::read_to_string(path).ok()?;
    let record = serde_json::from_str::<QuotaApiCacheRecord>(&content).ok()?;
    if record.version != API_CACHE_VERSION {
        return None;
    }
    if record.source != source {
        return None;
    }
    Some(record)
}

fn is_api_cache_valid(record: &QuotaApiCacheRecord) -> bool {
    let now_ms = Utc::now().timestamp_millis();
    now_ms - record.updated_at < API_CACHE_TTL_MS
}

fn api_cache_age_secs(record: &QuotaApiCacheRecord) -> i64 {
    let now_ms = Utc::now().timestamp_millis();
    std::cmp::max(0, (now_ms - record.updated_at) / 1000)
}

fn write_api_cache(
    source: &str,
    email: &str,
    project_id: Option<String>,
    payload: serde_json::Value,
) {
    if let Ok(path) = api_cache_path(source, email) {
        let record = QuotaApiCacheRecord {
            version: API_CACHE_VERSION,
            source: source.to_string(),
            email: email.to_string(),
            project_id,
            updated_at: Utc::now().timestamp_millis(),
            payload,
        };
        if let Ok(content) = serde_json::to_string_pretty(&record) {
            let _ = fs::write(path, content);
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct QuotaResponse {
    models: std::collections::HashMap<String, ModelInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ModelInfo {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(default)]
    disabled: Option<bool>,
    #[serde(rename = "tagTitle", default)]
    tag_title: Option<String>,
    #[serde(rename = "tagDescription", default)]
    tag_description: Option<String>,
    #[serde(rename = "quotaInfo")]
    quota_info: Option<QuotaInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
struct QuotaInfo {
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaFetchError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<u16>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_url: Option<String>,
}

pub fn format_google_validation_url(raw_url: &str, email: &str) -> String {
    let email = email.trim();
    if raw_url.trim().is_empty() || email.is_empty() {
        return raw_url.to_string();
    }

    match url::Url::parse(raw_url) {
        Ok(mut parsed) => {
            let host = match parsed.host_str() {
                Some(h) => h.to_ascii_lowercase(),
                None => return raw_url.to_string(),
            };
            let is_google_host = host == "accounts.google.com"
                || host == "google.com"
                || host.ends_with(".google.com");
            if !is_google_host {
                return raw_url.to_string();
            }

            let mut pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
            let has_valid_authuser = pairs.iter().any(|(k, v)| {
                k == "authuser"
                    && !v.trim().is_empty()
                    && !v.trim().chars().all(|c| c.is_ascii_digit())
            });
            let has_login_hint = pairs
                .iter()
                .any(|(k, v)| k == "login_hint" && !v.trim().is_empty());
            let has_email = pairs
                .iter()
                .any(|(k, v)| k == "Email" && !v.trim().is_empty());

            if !has_valid_authuser {
                pairs.retain(|(k, _)| k != "authuser");
                pairs.push(("authuser".to_string(), email.to_string()));
            }
            if !has_login_hint {
                pairs.retain(|(k, _)| k != "login_hint");
                pairs.push(("login_hint".to_string(), email.to_string()));
            }
            if !has_email {
                pairs.retain(|(k, _)| k != "Email");
                pairs.push(("Email".to_string(), email.to_string()));
            }

            parsed.query_pairs_mut().clear().extend_pairs(pairs);
            parsed.to_string()
        }
        Err(_) => raw_url.to_string(),
    }
}

pub fn parse_google_api_error_with_email(
    status: u16,
    text: &str,
    email: Option<&str>,
) -> QuotaFetchError {
    let mut message = if text.trim().is_empty() {
        format!("API returned status {}", status)
    } else {
        text.to_string()
    };
    let mut reason: Option<String> = None;
    let mut validation_url: Option<String> = None;

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(err_obj) = val.get("error") {
            if let Some(msg) = err_obj.get("message").and_then(|v| v.as_str()) {
                message = msg.to_string();
            }
            if let Some(details) = err_obj.get("details").and_then(|v| v.as_array()) {
                for detail in details {
                    if reason.is_none() {
                        if let Some(r) = detail.get("reason").and_then(|v| v.as_str()) {
                            reason = Some(r.to_string());
                        }
                    }
                    if validation_url.is_none() {
                        if let Some(metadata) = detail.get("metadata") {
                            if let Some(url) =
                                metadata.get("validation_url").and_then(|v| v.as_str())
                            {
                                validation_url = Some(url.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let msg_lower = message.to_ascii_lowercase();
    let is_region_blocked = reason.as_deref().is_some_and(|r| {
        matches!(
            r.trim().to_ascii_uppercase().as_str(),
            "UNSUPPORTED_LOCATION"
                | "LOCATION_NOT_ELIGIBLE"
                | "REGION_NOT_SUPPORTED"
                | "UNSUPPORTED_REGION"
                | "COUNTRY_NOT_SUPPORTED"
        )
    }) || msg_lower.contains("not available in your country")
        || msg_lower.contains("location is not supported")
        || msg_lower.contains("not eligible in your current location")
        || msg_lower.contains("unsupported region")
        || msg_lower.contains("region is not supported");

    if is_region_blocked {
        reason = Some("UNSUPPORTED_REGION".to_string());
    } else if reason.is_none() {
        if message.contains("Verify your account") {
            reason = Some("VALIDATION_REQUIRED".to_string());
        } else if message.contains("Subscription required") {
            reason = Some("SUBSCRIPTION_REQUIRED".to_string());
        }
    }

    if let Some(url) = validation_url.as_ref() {
        if let Some(email) = email {
            validation_url = Some(format_google_validation_url(url, email));
        }
    }

    QuotaFetchError {
        code: Some(status),
        message,
        reason,
        validation_url,
    }
}

#[derive(Debug, Clone)]
pub struct QuotaFetchResult {
    pub quota: QuotaData,
    pub error: Option<QuotaFetchError>,
}

#[derive(Debug, Deserialize)]
struct LoadProjectResponse {
    #[serde(rename = "cloudaicompanionProject")]
    project: Option<serde_json::Value>,
    #[serde(rename = "currentTier")]
    current_tier: Option<Tier>,
    #[serde(rename = "paidTier")]
    paid_tier: Option<Tier>,
    #[serde(rename = "allowedTiers")]
    allowed_tiers: Option<Vec<AllowedTier>>,
}

#[derive(Debug, Deserialize)]
struct AllowedTier {
    id: Option<String>,
    #[serde(rename = "isDefault")]
    is_default: Option<bool>,
    #[serde(rename = "usesGcpTos")]
    uses_gcp_tos: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Tier {
    id: Option<String>,
    #[serde(rename = "usesGcpTos")]
    uses_gcp_tos: Option<bool>,
}

fn build_load_code_assist_payload(project_id: Option<&str>) -> serde_json::Value {
    let mut payload = json!({
        "metadata": build_cloud_code_metadata(project_id),
        "mode": "FULL_ELIGIBILITY_CHECK"
    });
    if let Some(project_id) = project_id.filter(|id| !id.trim().is_empty()) {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "cloudaicompanionProject".to_string(),
                serde_json::Value::String(project_id.to_string()),
            );
        }
    }
    payload
}

fn extract_project_id(value: &serde_json::Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    if let Some(obj) = value.as_object() {
        if let Some(id_value) = obj.get("id") {
            if let Some(id) = id_value.as_str() {
                if !id.is_empty() {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct ProjectMetadataResult {
    pub project_id: Option<String>,
    pub subscription_tier: Option<String>,
    pub is_gcp_tos: Option<bool>,
}

pub async fn fetch_project_metadata_for_token(
    token: &TokenData,
    email: &str,
) -> ProjectMetadataResult {
    let ctx = QuotaCloudCodeContext::from_token(token);
    fetch_project_metadata_with_context(&token.access_token, email, &ctx).await
}

pub async fn fetch_project_metadata_with_context(
    access_token: &str,
    email: &str,
    ctx: &QuotaCloudCodeContext,
) -> ProjectMetadataResult {
    let client = crate::utils::http::shared_client();
    let mut subscription_tier: Option<String> = None;
    let last_error: Option<String>;
    let mut resolved_is_gcp_tos: Option<bool> = None;
    let base_url = resolve_cloud_code_base_url(ctx);
    let ua = build_load_code_assist_user_agent();
    let x_goog_api_client = load_code_assist_x_goog_api_client();
    let preferred_project_id = ctx
        .preferred_project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    crate::modules::logger::log_info(&format!(
        "[Quota][loadCodeAssist] account={} url={}/{} user-agent=\"{}\" x-goog-api-client=\"{}\"",
        email, base_url, LOAD_CODE_ASSIST_PATH, ua, x_goog_api_client
    ));

    let response = client
        .post(format!("{}/{}", base_url, LOAD_CODE_ASSIST_PATH))
        .bearer_auth(access_token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, &ua)
        .header("x-goog-api-client", &x_goog_api_client)
        .header(reqwest::header::ACCEPT, "*/*")
        .header(reqwest::header::ACCEPT_ENCODING, "gzip, deflate")
        .json(&build_load_code_assist_payload(
            preferred_project_id.as_deref(),
        ))
        .send()
        .await;

    match response {
        Ok(res) => {
            let status = res.status();
            let headers = res.headers().clone();
            if status.is_success() {
                match res.text().await {
                    Ok(text) => match serde_json::from_str::<LoadProjectResponse>(&text) {
                        Ok(data) => {
                            let paid_tier_id =
                                data.paid_tier.as_ref().and_then(|tier| tier.id.clone());
                            let current_tier_id =
                                data.current_tier.as_ref().and_then(|tier| tier.id.clone());
                            subscription_tier = paid_tier_id.clone().or(current_tier_id.clone());

                            let detected_gcp_tos = data
                                .current_tier
                                .as_ref()
                                .and_then(|t| t.uses_gcp_tos)
                                .or_else(|| {
                                    data.allowed_tiers.as_ref().and_then(|tiers| {
                                        tiers
                                            .iter()
                                            .find(|t| t.is_default.unwrap_or(false))
                                            .and_then(|t| t.uses_gcp_tos)
                                    })
                                });
                            if detected_gcp_tos.is_some() {
                                resolved_is_gcp_tos = detected_gcp_tos;
                            }

                            if subscription_tier.is_some() {
                                log_subscription_tier_result(
                                    email,
                                    subscription_tier.as_ref(),
                                    "loadCodeAssist 正常返回",
                                );
                            } else {
                                let allowed_tier_preview = data
                                    .allowed_tiers
                                    .as_ref()
                                    .map(|tiers| {
                                        tiers
                                            .iter()
                                            .filter_map(|tier| tier.id.as_deref())
                                            .collect::<Vec<_>>()
                                            .join(",")
                                    })
                                    .unwrap_or_else(|| "-".to_string());
                                let reason = format!(
                                    "loadCodeAssist 成功但无 tier: paidTier={:?}, currentTier={:?}, allowedTiers=[{}], hasProject={}",
                                    paid_tier_id,
                                    current_tier_id,
                                    allowed_tier_preview,
                                    data.project.is_some()
                                );
                                log_subscription_tier_result(
                                    email,
                                    subscription_tier.as_ref(),
                                    &reason,
                                );
                            }

                            let response_project_id = data
                                .project
                                .as_ref()
                                .and_then(extract_project_id)
                                .filter(|id| {
                                    !id.trim().is_empty() && id.trim() != "aicode-consumers"
                                });
                            if let Some(project_id) = response_project_id {
                                return ProjectMetadataResult {
                                    project_id: Some(project_id),
                                    subscription_tier,
                                    is_gcp_tos: resolved_is_gcp_tos,
                                };
                            }

                            // 极低风控策略：不再主动调用有服务端写副作用的 onboardUser 接口
                            return ProjectMetadataResult {
                                project_id: None,
                                subscription_tier,
                                is_gcp_tos: resolved_is_gcp_tos,
                            };
                        }
                        Err(err) => {
                            last_error = Some(format!("loadCodeAssist 解析失败: {}", err));
                            let header_info = format!(
                                "status={}, content-type={}, content-encoding={}, content-length={}",
                                status,
                                header_value(&headers, reqwest::header::CONTENT_TYPE),
                                header_value(&headers, reqwest::header::CONTENT_ENCODING),
                                header_value(&headers, reqwest::header::CONTENT_LENGTH)
                            );
                            crate::modules::logger::log_error(&format!(
                                "❌ [{}] loadCodeAssist 解析失败: {}, {}",
                                email, err, header_info
                            ));
                            crate::modules::logger::log_error(&format!(
                                "❌ [{}] loadCodeAssist 原始响应长度: {}",
                                email,
                                text.len()
                            ));
                        }
                    },
                    Err(err) => {
                        last_error = Some(format!("loadCodeAssist 读取失败: {}", err));
                        let header_info = format!(
                            "status={}, content-type={}, content-encoding={}, content-length={}",
                            status,
                            header_value(&headers, reqwest::header::CONTENT_TYPE),
                            header_value(&headers, reqwest::header::CONTENT_ENCODING),
                            header_value(&headers, reqwest::header::CONTENT_LENGTH)
                        );
                        crate::modules::logger::log_error(&format!(
                            "❌ [{}] loadCodeAssist 请求失败: {}, {}",
                            email, err, header_info
                        ));
                    }
                }
            } else if status == reqwest::StatusCode::UNAUTHORIZED {
                let text = res.text().await.unwrap_or_default();
                let reason = format!(
                    "loadCodeAssist 返回 401 Unauthorized, base={}, body_len={}",
                    base_url,
                    text.len()
                );
                log_subscription_tier_result(email, subscription_tier.as_ref(), &reason);
                return ProjectMetadataResult {
                    project_id: None,
                    subscription_tier,
                    is_gcp_tos: resolved_is_gcp_tos,
                };
            } else if status == reqwest::StatusCode::FORBIDDEN {
                let text = res.text().await.unwrap_or_default();
                let reason = format!(
                    "loadCodeAssist 返回 403 Forbidden, base={}, body_len={}",
                    base_url,
                    text.len()
                );
                log_subscription_tier_result(email, subscription_tier.as_ref(), &reason);
                return ProjectMetadataResult {
                    project_id: None,
                    subscription_tier,
                    is_gcp_tos: resolved_is_gcp_tos,
                };
            } else {
                let text = res.text().await.unwrap_or_default();
                last_error = Some(format!(
                    "loadCodeAssist 失败: status={}, base={}, body_len={}",
                    status,
                    base_url,
                    text.len()
                ));
            }
        }
        Err(e) => {
            last_error = Some(format!(
                "loadCodeAssist 网络错误: base={}, error={}",
                base_url, e
            ));
        }
    }

    if let Some(err) = last_error {
        crate::modules::logger::log_error(&format!("❌ [{}] loadCodeAssist 失败: {}", email, err));
        log_subscription_tier_result(email, subscription_tier.as_ref(), &err);
    } else {
        log_subscription_tier_result(email, subscription_tier.as_ref(), "未知错误");
    }

    ProjectMetadataResult {
        project_id: None,
        subscription_tier,
        is_gcp_tos: resolved_is_gcp_tos,
    }
}

fn build_quota_data_from_response(
    quota_response: QuotaResponse,
    subscription_tier: Option<String>,
    quota_summary: Option<serde_json::Value>,
    is_gcp_tos: Option<bool>,
    project_id: Option<String>,
) -> QuotaData {
    let mut quota_data = QuotaData::new();
    let is_free_tier = subscription_tier
        .as_deref()
        .map(str::to_lowercase)
        .map(|s| s.contains("free") || (!s.contains("pro") && !s.contains("ultra")))
        .unwrap_or(false);
    quota_data.quota_summary_stale = if is_free_tier {
        false
    } else {
        !quota_summary
            .as_ref()
            .and_then(|summary| summary.get("groups"))
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                !groups.is_empty()
                    && groups.iter().all(|group| {
                        group
                            .get("buckets")
                            .and_then(Value::as_array)
                            .is_some_and(|buckets| {
                                !buckets.is_empty()
                                    && buckets.iter().all(|bucket| {
                                        bucket
                                            .get("bucketId")
                                            .and_then(Value::as_str)
                                            .is_some_and(|id| !id.is_empty())
                                            && bucket
                                                .get("remainingFraction")
                                                .and_then(Value::as_f64)
                                                .is_some()
                                    })
                            })
                    })
            })
    };
    if !quota_data.quota_summary_stale {
        quota_data.quota_summary_updated_at = Some(quota_data.last_updated);
    }

    let has_any_models = !quota_response.models.is_empty();
    let mut detected_paid_pro_lock = false;

    for (name, info) in quota_response.models {
        if is_paid_pro_locked_model(&info) {
            detected_paid_pro_lock = true;
        }
        if info.disabled == Some(true) || name.to_ascii_lowercase().contains("disabled") {
            continue;
        }
        let display_name = info
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(quota_info) = info.quota_info {
            let Some(fraction) = quota_info.remaining_fraction else {
                continue;
            };
            let percentage = fraction_to_percentage(fraction);
            let reset_time = quota_info.reset_time.unwrap_or_default();
            let lower = name.to_ascii_lowercase();
            if lower.contains("gemini") || lower.contains("claude") || lower.contains("gpt") {
                quota_data.add_model(name, display_name, percentage, reset_time);
            }
        }
    }

    if let Some(summary) = quota_summary {
        if let Some(groups) = summary.get("groups").and_then(|v| v.as_array()) {
            for group in groups {
                if let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) {
                    for bucket in buckets {
                        let bucket_id = bucket
                            .get("bucketId")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let display_name = bucket
                            .get("displayName")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let remaining_fraction =
                            bucket.get("remainingFraction").and_then(|v| v.as_f64());
                        let reset_time = bucket
                            .get("resetTime")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());

                        if let (Some(id), Some(fraction)) = (bucket_id, remaining_fraction) {
                            let percentage = fraction_to_percentage(fraction);
                            let reset_str = reset_time.unwrap_or_default();
                            quota_data.add_model(id, display_name, percentage, reset_str);
                        }
                    }
                }
            }
        }
    }

    if has_any_models {
        quota_data.has_paid_pro_lock = Some(detected_paid_pro_lock);
    }
    quota_data.subscription_tier = subscription_tier;
    quota_data.is_gcp_tos = is_gcp_tos;
    quota_data.project_id = project_id;
    reconcile_summary_buckets_with_models(&mut quota_data);
    quota_data
}

pub(crate) fn fraction_to_percentage(fraction: f64) -> i32 {
    ((fraction.clamp(0.0, 1.0) * 100.0) + 1e-6).floor() as i32
}

/// 仅当禁用项明确标记为 Paid Pro 专属（区分于 Ultra 独占锁）时返回 true
fn is_paid_pro_locked_model(info: &ModelInfo) -> bool {
    if info.disabled != Some(true) {
        return false;
    }
    let tag_title = info
        .tag_title
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if tag_title == "paid pro" {
        return true;
    }
    let tag_desc = info
        .tag_description
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    tag_desc.contains("paid google ai pro") && tag_desc.contains("not included")
}

pub(crate) fn is_summary_bucket(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "3p-5h"
            | "claude:5h"
            | "3p-weekly"
            | "claude:weekly"
            | "gemini-5h"
            | "gemini:5h"
            | "gemini-weekly"
            | "gemini:weekly"
    )
}

/// 校准云端或本地汇总分桶返回假 100%（无 resetTime）但同组实际模型已消耗/耗尽的情况
pub(crate) fn reconcile_summary_buckets_with_models(quota: &mut QuotaData) {
    type GroupRule = (&'static [&'static str], &'static [&'static str], fn(&str) -> bool);
    let rules: &[GroupRule] = &[
        (
            &["gemini-weekly", "gemini:weekly"],
            &["gemini-5h", "gemini:5h"],
            |lower| {
                lower.contains("gemini")
                    && !lower.contains("disabled")
                    && !lower.contains("sonar")
                    && !lower.contains("image")
            },
        ),
        (
            &["3p-weekly", "claude:weekly"],
            &["3p-5h", "claude:5h"],
            |lower| {
                (lower.contains("claude") || lower.contains("gpt"))
                    && !lower.contains("disabled")
                    && !lower.contains("sonar")
            },
        ),
    ];

    let ref_ts = if quota.last_updated > 0 {
        quota.last_updated
    } else {
        Utc::now().timestamp()
    };

    for (weekly_names, five_h_names, matcher) in rules {
        let min_model = quota
            .models
            .iter()
            .filter(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                !is_summary_bucket(&lower) && matcher(&lower)
            })
            .min_by(|a, b| {
                a.percentage
                    .cmp(&b.percentage)
                    .then_with(|| b.reset_time.trim().is_empty().cmp(&a.reset_time.trim().is_empty()))
                    .then_with(|| b.reset_time.cmp(&a.reset_time))
            })
            .cloned();

        let Some(min_model) = min_model else {
            continue;
        };
        if min_model.percentage >= 100 {
            continue;
        }

        let weekly_idx = quota.models.iter().position(|m| {
            let lower = m.name.trim().to_ascii_lowercase();
            weekly_names.iter().any(|target| lower == *target)
        });
        let five_h_idx = quota.models.iter().position(|m| {
            let lower = m.name.trim().to_ascii_lowercase();
            five_h_names.iter().any(|target| lower == *target)
        });

        let reset_ts = chrono::DateTime::parse_from_rfc3339(min_model.reset_time.trim())
            .ok()
            .map(|dt| dt.timestamp());
        let is_long_window = reset_ts.is_some_and(|ts| ts - ref_ts > 5 * 3600 + 300);

        if is_long_window {
            if let Some(w_idx) = weekly_idx {
                if quota.models[w_idx].percentage > min_model.percentage {
                    quota.models[w_idx].percentage = min_model.percentage;
                    if quota.models[w_idx].reset_time.trim().is_empty()
                        && !min_model.reset_time.trim().is_empty()
                    {
                        quota.models[w_idx].reset_time = min_model.reset_time.clone();
                    }
                }
            }
            continue;
        }

        let weekly_reflects = weekly_idx
            .is_some_and(|idx| quota.models[idx].percentage <= min_model.percentage);
        let five_h_reflects = five_h_idx
            .is_some_and(|idx| quota.models[idx].percentage <= min_model.percentage);
        if weekly_reflects || five_h_reflects {
            continue;
        }

        let weekly_missing_reset = weekly_idx
            .is_some_and(|idx| quota.models[idx].reset_time.trim().is_empty());
        if weekly_missing_reset {
            if let Some(w_idx) = weekly_idx {
                quota.models[w_idx].percentage = min_model.percentage;
                if !min_model.reset_time.trim().is_empty() {
                    quota.models[w_idx].reset_time = min_model.reset_time.clone();
                }
            }
        } else if let Some(h_idx) = five_h_idx {
            quota.models[h_idx].percentage = min_model.percentage;
            if quota.models[h_idx].reset_time.trim().is_empty()
                && !min_model.reset_time.trim().is_empty()
            {
                quota.models[h_idx].reset_time = min_model.reset_time.clone();
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DisplayQuotas {
    pub gemini_weekly: Option<crate::models::quota::ModelQuota>,
    pub gemini_5h: Option<crate::models::quota::ModelQuota>,
    pub claude_weekly: Option<crate::models::quota::ModelQuota>,
    pub claude_5h: Option<crate::models::quota::ModelQuota>,
}

/// 统一提取主窗口与底栏胶囊共用的周限额与 5h 限额分桶
pub(crate) fn extract_display_quotas(quota: &QuotaData) -> DisplayQuotas {
    let find_exact = |names: &[&str]| -> Option<crate::models::quota::ModelQuota> {
        quota
            .models
            .iter()
            .find(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                names.iter().any(|target| lower == *target)
            })
            .cloned()
    };

    let gemini_5h = find_exact(&["gemini-5h", "gemini:5h"]);
    let mut gemini_weekly = find_exact(&["gemini-weekly", "gemini:weekly"]);
    let claude_5h = find_exact(&["3p-5h", "claude:5h"]);
    let mut claude_weekly = find_exact(&["3p-weekly", "claude:weekly"]);

    if gemini_weekly.is_none() && gemini_5h.is_none() {
        gemini_weekly = quota
            .models
            .iter()
            .filter(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                !is_summary_bucket(&lower)
                    && lower.contains("gemini")
                    && !lower.contains("disabled")
                    && !lower.contains("image")
                    && !lower.contains("sonar")
            })
            .min_by_key(|m| m.percentage)
            .cloned();
    }

    if claude_weekly.is_none() && claude_5h.is_none() {
        claude_weekly = quota
            .models
            .iter()
            .filter(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                !is_summary_bucket(&lower)
                    && (lower.contains("claude")
                        || lower.contains("sonnet")
                        || lower.contains("opus")
                        || lower.contains("gpt"))
                    && !lower.contains("disabled")
                    && !lower.contains("sonar")
            })
            .min_by_key(|m| m.percentage)
            .cloned();
    }

    DisplayQuotas {
        gemini_weekly,
        gemini_5h,
        claude_weekly,
        claude_5h,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ModelCapabilityRank {
    pub max_claude_version: (u32, u32),
    pub max_gemini_major: u32,
    pub top_gemini_family_count: usize,
}

fn normalize_chat_model_family(raw_name: &str) -> Option<String> {
    let mut lower = raw_name.trim().to_ascii_lowercase();
    if lower.is_empty()
        || is_summary_bucket(&lower)
        || lower.contains("disabled")
        || lower.contains("sonar")
        || lower.contains("image")
        || lower.starts_with("tab_")
    {
        return None;
    }
    const SUFFIXES: &[&str] = &[
        "-low",
        "-medium",
        "-high",
        "-xhigh",
        "-tiered",
        "-thinking",
    ];
    loop {
        let mut stripped = false;
        for suffix in SUFFIXES {
            if let Some(prefix) = lower.strip_suffix(suffix) {
                lower = prefix.to_string();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    (!lower.is_empty()).then_some(lower)
}

fn parse_version_numbers(family: &str) -> Vec<u32> {
    family
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u32>().ok())
        .collect()
}

pub(crate) fn compute_model_capability_rank(quota: &QuotaData) -> (bool, ModelCapabilityRank) {
    let mut all_families = std::collections::HashSet::new();
    let mut gemini_families: std::collections::HashSet<(u32, String)> =
        std::collections::HashSet::new();
    let mut max_claude_version = (0u32, 0u32);

    for model in &quota.models {
        let Some(family) = normalize_chat_model_family(&model.name) else {
            continue;
        };
        let nums = parse_version_numbers(&family);
        if family.contains("claude") || family.contains("opus") || family.contains("sonnet") {
            let major = nums.first().copied().unwrap_or(0);
            let minor = nums.get(1).copied().unwrap_or(0);
            max_claude_version = max_claude_version.max((major, minor));
        } else if family.starts_with("gemini") {
            let major = nums.first().copied().unwrap_or(0);
            gemini_families.insert((major, family.clone()));
        }
        all_families.insert(family);
    }

    let max_gemini_major = gemini_families.iter().map(|(m, _)| *m).max().unwrap_or(0);
    let top_gemini_family_count = if max_gemini_major > 0 {
        gemini_families
            .iter()
            .filter(|(m, _)| *m == max_gemini_major)
            .count()
    } else {
        0
    };

    (
        !all_families.is_empty(),
        ModelCapabilityRank {
            max_claude_version,
            max_gemini_major,
            top_gemini_family_count,
        },
    )
}

pub(crate) fn is_pro_quota(quota: &QuotaData) -> bool {
    let raw_tier = quota
        .subscription_tier
        .as_deref()
        .or(quota.tier_id.as_deref())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if raw_tier.contains("free") {
        return false;
    }
    let has_5h_bucket = quota.models.iter().any(|m| {
        matches!(
            m.name.trim().to_ascii_lowercase().as_str(),
            "gemini-5h" | "gemini:5h" | "3p-5h" | "claude:5h"
        )
    });
    raw_tier.contains("pro")
        || raw_tier.contains("ultra")
        || raw_tier.contains("g1")
        || raw_tier.contains("standard")
        || raw_tier.contains("paid")
        || has_5h_bucket
}

#[derive(Debug, Clone)]
pub(crate) struct AccountLabelState {
    /// 界面最终展示的标签名（Ultra / Pro / Pixel / Edu / Free）
    pub display_label: String,
    /// 云端实际检测出的权益档位（供悬停提示核对）
    pub actual_tier: &'static str,
    /// 用户选择的标签是否与云端实际权益一致（一致绿，不符红）
    pub verified: bool,
}

pub(crate) fn normalize_custom_label(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(str::trim).unwrap_or("").to_ascii_lowercase().as_str() {
        "ultra" => Some("Ultra"),
        "pro" => Some("Pro"),
        "pixel" => Some("Pixel"),
        "edu" => Some("Edu"),
        "free" => Some("Free"),
        _ => None,
    }
}

fn is_ultra_quota(quota: &QuotaData) -> bool {
    quota
        .subscription_tier
        .as_deref()
        .or(quota.tier_id.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("ultra")
}

/// 综合解析全部账号的展示标签、真实权益档位与红绿核验结果：
/// 1. 真实档位识别：Ultra -> Pro（满血版，对应 Pro/Pixel）-> Edu（含 Paid Pro 锁或跨账号低档）-> Free；
/// 2. 红绿核验：手动选定标签（或未手选时的初始检测值）与真实档位匹配且账号未禁用则为 true（绿），否则为 false（红）。
pub(crate) fn resolve_account_label_states(
    accounts: &[crate::models::Account],
) -> std::collections::HashMap<String, AccountLabelState> {
    let mut actual_map: std::collections::HashMap<&str, &'static str> =
        std::collections::HashMap::with_capacity(accounts.len());
    let mut pro_entries: Vec<(&str, Option<bool>, bool, ModelCapabilityRank)> = Vec::new();

    for acc in accounts {
        let Some(ref q) = acc.quota else {
            actual_map.insert(&acc.id, "Free");
            continue;
        };
        if is_ultra_quota(q) {
            actual_map.insert(&acc.id, "Ultra");
            continue;
        }
        if !is_pro_quota(q) {
            actual_map.insert(&acc.id, "Free");
            continue;
        }
        let (has_models, rank) = compute_model_capability_rank(q);
        pro_entries.push((&acc.id, q.has_paid_pro_lock, has_models, rank));
    }

    let any_explicit_paid_pro_lock = pro_entries
        .iter()
        .any(|(_, lock, _, _)| *lock == Some(true));
    let benchmark_rank = pro_entries
        .iter()
        .filter(|(_, lock, has_models, _)| *has_models && *lock != Some(true))
        .map(|(_, _, _, rank)| *rank)
        .max()
        .or_else(|| {
            pro_entries
                .iter()
                .filter(|(_, _, has_models, _)| *has_models)
                .map(|(_, _, _, rank)| *rank)
                .max()
        });

    for (id, lock, has_models, rank) in pro_entries {
        let actual = if lock == Some(true) {
            "Edu"
        } else if lock.is_none() || !any_explicit_paid_pro_lock {
            if has_models && benchmark_rank.is_some_and(|bench| rank < bench) {
                "Edu"
            } else {
                "Pro"
            }
        } else {
            "Pro"
        };
        actual_map.insert(id, actual);
    }

    let mut out = std::collections::HashMap::with_capacity(accounts.len());
    for acc in accounts {
        let actual_kind = actual_map.get(acc.id.as_str()).copied().unwrap_or("Free");
        let default_label = if actual_kind == "Pro" {
            "Pixel"
        } else {
            actual_kind
        };
        let selected = normalize_custom_label(acc.custom_label.as_deref()).unwrap_or(default_label);

        let is_unusable = acc.disabled
            || acc.quota.as_ref().is_some_and(|q| q.is_forbidden)
            || acc.quota_error.as_ref().is_some_and(|e| {
                matches!(
                    e.reason.as_deref(),
                    Some("VALIDATION_REQUIRED") | Some("UNSUPPORTED_REGION") | Some("invalid_grant")
                )
            });

        let verified = if is_unusable {
            false
        } else if acc.quota.is_none() {
            acc.quota_error.is_none() || selected == "Free"
        } else {
            match selected {
                "Ultra" => actual_kind == "Ultra",
                "Pro" | "Pixel" => actual_kind == "Pro",
                "Edu" => actual_kind == "Edu",
                "Free" => actual_kind == "Free",
                _ => false,
            }
        };

        out.insert(
            acc.id.clone(),
            AccountLabelState {
                display_label: selected.to_string(),
                actual_tier: actual_kind,
                verified,
            },
        );
    }

    out
}

#[cfg(test)]
pub(crate) fn resolve_account_badges(
    accounts: &[crate::models::Account],
) -> std::collections::HashMap<String, String> {
    resolve_account_label_states(accounts)
        .into_iter()
        .map(|(k, v)| (k, v.display_label))
        .collect()
}

/// Merge only real quota windows from this account's last successful summary.
/// Fresh model-level data remains fresh; no model name is interpreted as a window.
pub(crate) fn preserve_failed_quota_summary(quota: &mut QuotaData, previous: Option<&QuotaData>) {
    if !quota.quota_summary_stale || quota.is_forbidden {
        return;
    }
    let Some(previous) = previous else {
        return;
    };
    if previous.is_forbidden
        || previous.project_id != quota.project_id
        || previous.subscription_tier != quota.subscription_tier
    {
        return;
    }
    for model in previous
        .models
        .iter()
        .filter(|model| is_summary_bucket(&model.name))
    {
        if !quota
            .models
            .iter()
            .any(|current| current.name == model.name)
        {
            quota.models.push(model.clone());
        }
    }
    if quota
        .models
        .iter()
        .any(|model| is_summary_bucket(&model.name))
    {
        quota.quota_summary_updated_at = previous
            .quota_summary_updated_at
            .or_else(|| (!previous.quota_summary_stale).then_some(previous.last_updated));
    }
}

pub async fn fetch_quota_for_token(
    token: &TokenData,
    email: &str,
    skip_cache: bool,
) -> (
    ProjectMetadataResult,
    crate::error::AppResult<QuotaFetchResult>,
) {
    let ctx = QuotaCloudCodeContext::from_token(token);
    let meta = fetch_project_metadata_with_context(&token.access_token, email, &ctx).await;
    let quota =
        fetch_quota_with_project_metadata(&token.access_token, email, skip_cache, &ctx, &meta)
            .await;
    (meta, quota)
}

async fn fetch_quota_with_project_metadata(
    access_token: &str,
    email: &str,
    skip_cache: bool,
    ctx: &QuotaCloudCodeContext,
    meta: &ProjectMetadataResult,
) -> crate::error::AppResult<QuotaFetchResult> {
    use crate::error::AppError;

    let base_url = resolve_cloud_code_base_url(ctx);
    let resolved_project_id =
        valid_cloud_code_project_id(meta.project_id.as_deref()).map(ToOwned::to_owned);
    let subscription_tier = meta.subscription_tier.clone();
    let is_gcp_tos = meta.is_gcp_tos;
    let effective_project_id = resolved_project_id
        .clone()
        .or_else(|| ctx.preferred_project_id.clone())
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty() && id != "aicode-consumers");

    // 保留缓存，但缓存命中前仍先执行项目识别流程。
    if !skip_cache {
        if let Some(record) = read_api_cache("authorized", email) {
            let is_dirty_cache = record
                .project_id
                .as_deref()
                .map(|p| p.trim() == "aicode-consumers")
                .unwrap_or(false);
            if !is_dirty_cache
                && is_api_cache_valid(&record)
                && record.project_id == effective_project_id
            {
                crate::modules::logger::log_info(&format!(
                    "[QuotaApiCache] Using api cache for {} (age: {}s)",
                    email,
                    api_cache_age_secs(&record),
                ));
                if let Ok(quota_response) =
                    serde_json::from_value::<QuotaResponse>(record.payload.clone())
                {
                    let quota_summary = record.payload.get("quota_summary").cloned();
                    let mut quota_data = build_quota_data_from_response(
                        quota_response,
                        subscription_tier.clone(),
                        quota_summary,
                        is_gcp_tos,
                        resolved_project_id.clone(),
                    );
                    // A cache hit is not a new successful query.
                    quota_data.last_updated = record.updated_at / 1000;
                    if quota_data.quota_summary_updated_at.is_some() {
                        quota_data.quota_summary_updated_at = Some(record.updated_at / 1000);
                    }
                    return Ok(QuotaFetchResult {
                        quota: quota_data,
                        error: None,
                    });
                }
            } else {
                crate::modules::logger::log_info(&format!(
                    "[QuotaApiCache] Cache expired or project changed for {} (age: {}s), fetching from network",
                    email,
                    api_cache_age_secs(&record),
                ));
            }
        }
    }

    let client = crate::utils::http::shared_client();
    let payload = effective_project_id
        .as_ref()
        .filter(|id| !id.trim().is_empty() && id.trim() != "aicode-consumers")
        .map(|id| json!({ "project": id }))
        .unwrap_or_else(|| json!({}));
    let cloud_code_user_agent = build_cloud_code_user_agent();

    let max_retries = 3;

    for attempt in 1..=max_retries {
        match client
            .post(format!("{}/{}", base_url, FETCH_AVAILABLE_MODELS_PATH))
            .bearer_auth(access_token)
            .header(reqwest::header::USER_AGENT, &cloud_code_user_agent)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .json(&payload)
            .send()
            .await
        {
            Ok(response) => {
                if response.error_for_status_ref().is_err() {
                    let status = response.status();

                    if status == reqwest::StatusCode::FORBIDDEN {
                        crate::modules::logger::log_warn(&format!(
                            "账号无权限 (403 Forbidden), 标记为 forbidden 状态: {}",
                            email
                        ));
                        let text = response.text().await.unwrap_or_default();
                        let mut q = QuotaData::new();
                        q.is_forbidden = true;
                        q.subscription_tier = subscription_tier.clone();
                        q.is_gcp_tos = is_gcp_tos;
                        q.project_id = resolved_project_id.clone();
                        let parsed_error =
                            parse_google_api_error_with_email(status.as_u16(), &text, Some(email));
                        return Ok(QuotaFetchResult {
                            quota: q,
                            error: Some(parsed_error),
                        });
                    }

                    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || status == reqwest::StatusCode::UNAUTHORIZED
                    {
                        let text = response.text().await.unwrap_or_default();
                        let reason = format!("上游返回 {}", status);
                        trip_global_rate_limit_breaker(reason);
                        return Err(AppError::Unknown(format!(
                            "已触发风控熔断 ({}): {}",
                            status, text
                        )));
                    }

                    if attempt < max_retries {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        continue;
                    }

                    let text = response.text().await.unwrap_or_default();
                    return Err(AppError::Unknown(format!(
                        "API 错误: {} - {}",
                        status, text
                    )));
                }

                let body = response.text().await.map_err(AppError::Network)?;
                let mut payload_value: serde_json::Value = serde_json::from_str(&body)
                    .map_err(|e| AppError::Unknown(format!("API 响应解析失败: {}", e)))?;

                // Fetch retrieveUserQuotaSummary to get weekly and 5h buckets
                let mut quota_summary_val: Option<serde_json::Value> = None;
                let mut quota_summary_error: Option<QuotaFetchError> = None;
                let summary_url = format!("{}/v1internal:retrieveUserQuotaSummary", base_url);
                crate::modules::logger::log_info(&format!(
                    "[Quota] 发送 retrieveUserQuotaSummary, url: {}",
                    summary_url
                ));
                match client
                    .post(&summary_url)
                    .bearer_auth(access_token)
                    .header(reqwest::header::USER_AGENT, &cloud_code_user_agent)
                    .header(reqwest::header::ACCEPT_ENCODING, "gzip")
                    .json(&payload)
                    .send()
                    .await
                {
                    Ok(res) => {
                        let status = res.status();
                        crate::modules::logger::log_info(&format!(
                            "[Quota] retrieveUserQuotaSummary 返回状态码: {}",
                            status
                        ));
                        if status.is_success() {
                            if let Ok(summary_body) = res.text().await {
                                crate::modules::logger::log_info(&format!(
                                    "[Quota] retrieveUserQuotaSummary 响应长度: {}",
                                    summary_body.len()
                                ));
                                if let Ok(val) =
                                    serde_json::from_str::<serde_json::Value>(&summary_body)
                                {
                                    quota_summary_val = Some(val.clone());
                                    // Merge into payload_value for caching
                                    if let Some(obj) = payload_value.as_object_mut() {
                                        obj.insert("quota_summary".to_string(), val);
                                        crate::modules::logger::log_info(
                                            "[Quota] 成功将 quota_summary 合并到 payload_value",
                                        );
                                    }
                                } else {
                                    crate::modules::logger::log_error(
                                        "[Quota] retrieveUserQuotaSummary JSON 解析失败",
                                    );
                                }
                            } else {
                                crate::modules::logger::log_error(
                                    "[Quota] retrieveUserQuotaSummary 读取 body 失败",
                                );
                            }
                        } else {
                            let err_text = res.text().await.unwrap_or_default();
                            crate::modules::logger::log_warn(&format!(
                                "[Quota] retrieveUserQuotaSummary 请求未成功: {}, body: {}",
                                status, err_text
                            ));
                            if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                                || status == reqwest::StatusCode::UNAUTHORIZED
                            {
                                trip_global_rate_limit_breaker(format!(
                                    "retrieveUserQuotaSummary 返回 {}",
                                    status
                                ));
                            }
                            let parsed = parse_google_api_error_with_email(
                                status.as_u16(),
                                &err_text,
                                Some(email),
                            );
                            if parsed.reason.as_deref() == Some("VALIDATION_REQUIRED")
                                || parsed.validation_url.is_some()
                                || parsed.message.contains("Verify your account")
                            {
                                quota_summary_error = Some(parsed);
                            }
                        }
                    }
                    Err(e) => {
                        crate::modules::logger::log_warn(&format!(
                            "[Quota] retrieveUserQuotaSummary 发送失败: {}",
                            e
                        ));
                    }
                }

                write_api_cache(
                    "authorized",
                    email,
                    effective_project_id.clone(),
                    payload_value.clone(),
                );

                let quota_response: QuotaResponse = serde_json::from_value(payload_value)
                    .map_err(|e| AppError::Unknown(format!("API 响应解析失败: {}", e)))?;
                let quota_data = build_quota_data_from_response(
                    quota_response,
                    subscription_tier.clone(),
                    quota_summary_val,
                    is_gcp_tos,
                    resolved_project_id.clone(),
                );

                return Ok(QuotaFetchResult {
                    quota: quota_data,
                    error: quota_summary_error,
                });
            }
            Err(e) => {
                if attempt < max_retries {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                } else {
                    return Err(AppError::Network(e));
                }
            }
        }
    }

    Err(AppError::Unknown("配额查询失败".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_code_version_accepts_newer_and_trims_whitespace() {
        assert_eq!(resolve_cloud_code_version(" 2.26.0\n"), "2.26.0");
        assert_eq!(resolve_cloud_code_version(" 2.26.0.0\r\n"), "2.26.0.0");
    }

    #[test]
    fn cloud_code_version_preserves_minimum_for_stale_or_invalid_metadata() {
        assert_eq!(
            resolve_cloud_code_version("1.23.3"),
            DEFAULT_CLOUD_CODE_IDE_VERSION
        );
        assert_eq!(
            resolve_cloud_code_version("2.17.0"),
            DEFAULT_CLOUD_CODE_IDE_VERSION
        );
        assert_eq!(
            resolve_cloud_code_version("invalid"),
            DEFAULT_CLOUD_CODE_IDE_VERSION
        );
        assert_eq!(
            resolve_cloud_code_version(" \n"),
            DEFAULT_CLOUD_CODE_IDE_VERSION
        );
    }

    #[test]
    fn test_format_google_validation_url_empty_authuser() {
        let raw = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbtp&flowName=GlifWebSignIn&authuser";
        let email = "target@gmail.com";
        let formatted = format_google_validation_url(raw, email);

        let parsed = url::Url::parse(&formatted).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("authuser").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
        assert_eq!(
            pairs.get("login_hint").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
        assert_eq!(
            pairs.get("Email").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
        assert_eq!(pairs.get("plt").map(|s| s.as_str()), Some("AKgnsbtp"));
    }

    #[test]
    fn test_format_google_validation_url_numeric_authuser() {
        let raw = "https://accounts.google.com/signin/continue?authuser=0&continue=https%3A%2F%2Fdevelopers.google.com";
        let formatted = format_google_validation_url(raw, "target@gmail.com");

        let parsed = url::Url::parse(&formatted).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("authuser").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
        assert_eq!(
            pairs.get("login_hint").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
        assert_eq!(
            pairs.get("Email").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
    }

    #[test]
    fn test_format_google_validation_url_preserves_valid_email() {
        let raw = "https://accounts.google.com/signin/continue?authuser=existing%40gmail.com&continue=https%3A%2F%2Fdevelopers.google.com";
        let formatted = format_google_validation_url(raw, "target@gmail.com");

        let parsed = url::Url::parse(&formatted).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("authuser").map(|s| s.as_str()),
            Some("existing@gmail.com")
        );
        assert_eq!(
            pairs.get("login_hint").map(|s| s.as_str()),
            Some("target@gmail.com")
        );
    }

    #[test]
    fn test_format_google_validation_url_ignores_non_google_or_empty() {
        let raw = "https://example.com/verify?code=123";
        assert_eq!(format_google_validation_url(raw, "target@gmail.com"), raw);
        assert_eq!(format_google_validation_url(raw, ""), raw);

        let fake_host = "https://evil-google.com/signin?authuser";
        assert_eq!(
            format_google_validation_url(fake_host, "target@gmail.com"),
            fake_host
        );

        let query_substr = "https://attacker.com/login?redirect=accounts.google.com&authuser";
        assert_eq!(
            format_google_validation_url(query_substr, "target@gmail.com"),
            query_substr
        );
    }

    #[test]
    fn test_bucket_projection_countdown_and_auto_reset() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .timestamp();

        let slot_5h = crate::models::quota::ModelQuota {
            name: "gemini-5h".to_string(),
            display_name: None,
            percentage: 80,
            reset_time: "2026-11-30T14:23:00Z".to_string(),
        };
        let p5 = project_bucket(BucketKind::FiveHour, &slot_5h, now);
        assert!(!p5.is_reset);
        assert_eq!(p5.countdown_text, "4h23min");
        assert_eq!(p5.inline_summary, "5h 80% (4h23min)");

        // 跨过预计重置时间：零网络请求标为“已重置”
        let after = chrono::DateTime::parse_from_rfc3339("2026-11-30T14:25:00Z")
            .unwrap()
            .timestamp();
        let p5_reset = project_bucket(BucketKind::FiveHour, &slot_5h, after);
        assert!(p5_reset.is_reset);
        assert_eq!(p5_reset.percentage, 100);
        assert_eq!(p5_reset.countdown_text, "已重置");
        assert_eq!(p5_reset.inline_summary, "5h 已重置");

        // Week >= 1 天显示 3d5h
        let slot_week_long = crate::models::quota::ModelQuota {
            name: "gemini-weekly".to_string(),
            display_name: None,
            percentage: 60,
            reset_time: "2026-12-03T15:00:00Z".to_string(),
        };
        let pwl = project_bucket(BucketKind::Weekly, &slot_week_long, now);
        assert_eq!(pwl.countdown_text, "3d5h");
        assert_eq!(pwl.inline_summary, "Week 60% (3d5h)");

        // Week < 1 天显示 15h53min
        let slot_week_short = crate::models::quota::ModelQuota {
            name: "gemini-weekly".to_string(),
            display_name: None,
            percentage: 40,
            reset_time: "2026-12-01T01:53:00Z".to_string(),
        };
        let pws = project_bucket(BucketKind::Weekly, &slot_week_short, now);
        assert_eq!(pws.countdown_text, "15h53min");
        assert_eq!(pws.inline_summary, "Week 40% (15h53min)");
    }

    #[test]
    fn test_should_skip_cold_refresh_respects_weekly_exhaustion() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .timestamp();
        let token = TokenData::new(
            "a".into(),
            "r".into(),
            3600,
            Some("u@test.com".into()),
            None,
            None,
        );
        let mut acc = crate::models::Account::new("id1".into(), "u@test.com".into(), token);
        let mut q = QuotaData::new();
        q.add_model(
            "gemini-5h".into(),
            None,
            100,
            "2026-11-30T14:00:00Z".into(),
        );
        q.add_model(
            "gemini-weekly".into(),
            None,
            0,
            "2026-12-03T10:00:00Z".into(),
        );
        acc.quota = Some(q);
        // 5h=100% 但周桶耗尽：不能跳过手动刷新
        assert!(should_skip_cold_quota_refresh(&acc, now).is_none());

        // 5h=100% 且周桶已过重置时间：跳过云端查询
        let after_week = chrono::DateTime::parse_from_rfc3339("2026-12-04T00:00:00Z")
            .unwrap()
            .timestamp();
        assert!(should_skip_cold_quota_refresh(&acc, after_week).is_some());
    }

    #[test]
    fn test_health_state_three_enums() {
        let token = TokenData::new(
            "a".into(),
            "r".into(),
            3600,
            Some("u@test.com".into()),
            None,
            None,
        );
        let mut acc = crate::models::Account::new("id1".into(), "u@test.com".into(), token);
        assert_eq!(resolve_account_health_state(&acc, true), AccountHealthState::Active);
        assert_eq!(resolve_account_health_state(&acc, false), AccountHealthState::Dormant);
        acc.disabled = true;
        assert_eq!(resolve_account_health_state(&acc, true), AccountHealthState::Abnormal);
    }

    #[test]
    fn test_auto_rotate_locks_full_paid_pool_prioritizes_sooner_weekly_and_fixes_both_mode() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .timestamp();

        let make_acc = |id: &str,
                        tier: &str,
                        paid_pro_lock: Option<bool>,
                        custom_label: Option<&str>,
                        g5: Option<(i32, &str)>,
                        gw: Option<(i32, &str)>,
                        c5: Option<(i32, &str)>,
                        cw: Option<(i32, &str)>| {
            let email = format!("{}@test.com", id);
            let token = TokenData::new("a".into(), "r".into(), 3600, Some(email.clone()), None, None);
            let mut acc = crate::models::Account::new(id.into(), email, token);
            acc.custom_label = custom_label.map(str::to_string);
            let mut q = QuotaData::new();
            q.subscription_tier = Some(tier.into());
            q.has_paid_pro_lock = paid_pro_lock;
            if let Some((pct, rt)) = g5 {
                q.add_model("gemini-5h".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = gw {
                q.add_model("gemini-weekly".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = c5 {
                q.add_model("3p-5h".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = cw {
                q.add_model("3p-weekly".into(), None, pct, rt.into());
            }
            acc.quota = Some(q);
            acc
        };

        // 1. 当前账号：Gemini 归零、Claude 仍有 100% -> both 模式下应立即触发并精准锁定 Gemini 组
        let cur = make_acc(
            "cur",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((0, "2026-11-30T14:00:00Z")),
            Some((30, "2026-12-03T10:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        assert_eq!(
            detect_exhausted_target_for_mode(cur.quota.as_ref().unwrap(), "both", now),
            Some(ExhaustedQuotaTarget::Gemini)
        );
        assert_eq!(
            detect_exhausted_target_for_mode(cur.quota.as_ref().unwrap(), "claude", now),
            None
        );

        // 2. 候选池：
        // - edu_soon: 带 Paid Pro 锁的 Edu，虽然离周重置仅 1 小时且满额，必须跳过
        // - free_acc: Free 账号，必须跳过
        // - pro_manual_edu: 云端 Pro 但用户手动标成 Edu，必须跳过
        // - pro_no_gemini: 满血 Pro 但 Gemini 也是 0%（仅 Claude 100%），切 Gemini 时必须跳过
        // - pro_fresh_1: 全新满额未开表 Pro（卡片排前面）
        // - pro_far_wk: 正在倒计时，周重置还剩 5 天
        // - pro_soon_wk: 正在倒计时，周重置还剩 1 天（应最优先！）
        let edu_soon = make_acc(
            "edu_soon",
            "PRO",
            Some(true),
            Some("Pro"), // 即便误贴 Pro 标签，云端 actual_tier=Edu 也必须拦截
            Some((100, "2026-11-30T12:00:00Z")),
            Some((100, "2026-11-30T11:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        let free_acc = make_acc(
            "free_acc",
            "FREE",
            Some(false),
            Some("Free"),
            None,
            Some((100, "2026-11-30T11:30:00Z")),
            None,
            None,
        );
        let pro_manual_edu = make_acc(
            "pro_manual_edu",
            "PRO",
            Some(false),
            Some("Edu"),
            Some((100, "")),
            Some((80, "2026-11-30T11:30:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        let pro_no_gemini = make_acc(
            "pro_no_gemini",
            "PRO",
            Some(false),
            Some("Pixel"),
            Some((0, "2026-11-30T13:00:00Z")),
            Some((50, "2026-12-01T00:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        let pro_fresh_1 = make_acc(
            "pro_fresh_1",
            "PRO",
            Some(false),
            Some("Pixel"),
            Some((100, "")),
            Some((100, "")),
            Some((100, "")),
            Some((100, "")),
        );
        let pro_far_wk = make_acc(
            "pro_far_wk",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((100, "")),
            Some((70, "2026-12-05T10:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        let pro_soon_wk = make_acc(
            "pro_soon_wk",
            "PRO",
            Some(false),
            Some("Pixel"),
            Some((80, "2026-11-30T14:00:00Z")),
            Some((25, "2026-12-01T10:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );

        let pool = vec![
            cur.clone(),
            edu_soon,
            free_acc,
            pro_manual_edu,
            pro_no_gemini,
            pro_fresh_1.clone(),
            pro_far_wk,
            pro_soon_wk,
        ];
        let picked = select_best_auto_rotate_candidate(
            &pool,
            "cur",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should pick pro_soon_wk");
        assert_eq!(picked.account.id, "pro_soon_wk");

        // 3. 若只剩两个未开启周倒计时的全新满额满血号，严格按主窗口卡片先后顺序选择
        let pro_fresh_2 = make_acc(
            "pro_fresh_2",
            "ULTRA",
            Some(false),
            Some("Ultra"),
            Some((100, "")),
            Some((100, "")),
            Some((100, "")),
            Some((100, "")),
        );
        let fresh_pool = vec![cur.clone(), pro_fresh_1, pro_fresh_2];
        let picked_fresh = select_best_auto_rotate_candidate(
            &fresh_pool,
            "cur",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should pick card order first");
        assert_eq!(picked_fresh.account.id, "pro_fresh_1");

        // 4. 缺失目标分桶（Claude 为 None）不得误判为可用
        let no_claude_bucket = make_acc(
            "no_claude",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((100, "")),
            Some((100, "")),
            None,
            None,
        );
        assert!(select_best_auto_rotate_candidate(
            &[cur.clone(), no_claude_bucket],
            "cur",
            ExhaustedQuotaTarget::Claude,
            now,
        )
        .is_none());

        // 5. 手动停用（enabled = false）的满血近重置账号必须严格跳过
        let mut pro_paused = make_acc(
            "pro_paused",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((100, "2026-11-30T11:00:00Z")),
            Some((90, "2026-11-30T10:30:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        pro_paused.enabled = false;
        assert!(select_best_auto_rotate_candidate(
            &[cur, pro_paused],
            "cur",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .is_none());
    }
}
