use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose, Engine as _};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::models::{Account, AccountIndex, AccountSummary, QuotaData, QuotaErrorInfo, TokenData};
use crate::modules;

static ACCOUNT_INDEX_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));
// The desktop and IDE entry points share the current-account index and may
// target the same legacy client database.
pub(crate) static ANTIGRAVITY_SWITCH_GATE: std::sync::LazyLock<
    std::sync::Arc<tokio::sync::Semaphore>,
> = std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));

pub(crate) fn try_begin_antigravity_switch(
    gate: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    gate.clone()
        .try_acquire_owned()
        .map_err(|_| "ANTIGRAVITY_SWITCH_BUSY".to_string())
}

static LIST_ACCOUNTS_CACHE: std::sync::LazyLock<Mutex<Option<ListAccountsCacheEntry>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));
static LIST_ACCOUNTS_LOAD_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

const LIST_ACCOUNTS_CACHE_TTL_MS: u64 = 2500;

const ACCOUNTS_INDEX: &str = "accounts.json";
const ACCOUNTS_DIR: &str = "accounts";
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedTokenEnvelope {
    version: u32,
    algorithm: String,
    key_id: String,
    nonce: String,
    ciphertext: String,
    encrypted_at: i64,
}

// 仅用于读取历史“只加密 token”格式；新写入统一使用 secure_account_storage 整文件加密。
const LEGACY_TOKEN_KEY_FILE: &str = "account-token.key";
const LEGACY_TOKEN_VERSION: u32 = 1;

fn legacy_token_cipher() -> Result<Aes256Gcm, String> {
    let path = get_data_dir()?.join(LEGACY_TOKEN_KEY_FILE);
    let key = if path.exists() {
        let raw = fs::read_to_string(&path).map_err(|e| format!("读取历史账号密钥失败: {}", e))?;
        let bytes = general_purpose::STANDARD
            .decode(raw.trim())
            .map_err(|e| format!("解析历史账号密钥失败: {}", e))?;
        if bytes.len() != 32 {
            return Err("历史账号密钥长度无效".to_string());
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        key
    } else {
        return Err("历史账号密钥不存在".to_string());
    };
    Aes256Gcm::new_from_slice(&key).map_err(|e| format!("初始化历史账号加密失败: {}", e))
}

fn decrypt_legacy_token_envelope(envelope: &EncryptedTokenEnvelope) -> Result<TokenData, String> {
    if envelope.version != LEGACY_TOKEN_VERSION {
        return Err("历史账号 token 加密版本不受支持".to_string());
    }
    let cipher = legacy_token_cipher()?;
    let nonce = general_purpose::STANDARD
        .decode(envelope.nonce.trim())
        .map_err(|e| format!("解析历史账号 nonce 失败: {}", e))?;
    if nonce.len() != 12 {
        return Err("历史账号 nonce 长度无效".to_string());
    }
    let ciphertext = general_purpose::STANDARD
        .decode(envelope.ciphertext.trim())
        .map_err(|e| format!("解析历史账号密文失败: {}", e))?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|e| format!("解密历史账号 token 失败: {:?}", e))?;
    serde_json::from_slice::<TokenData>(&plaintext)
        .map_err(|e| format!("解析历史账号 token 明文失败: {}", e))
}

#[derive(Clone)]
struct ListAccountsCacheEntry {
    cached_at: Instant,
    accounts: Vec<Account>,
}

fn invalidate_list_accounts_cache() {
    if let Ok(mut cache) = LIST_ACCOUNTS_CACHE.lock() {
        *cache = None;
    }
}

fn read_list_accounts_cache() -> Option<Vec<Account>> {
    let Ok(cache) = LIST_ACCOUNTS_CACHE.lock() else {
        return None;
    };

    let entry = cache.as_ref()?;

    if entry.cached_at.elapsed() > Duration::from_millis(LIST_ACCOUNTS_CACHE_TTL_MS) {
        return None;
    }

    Some(entry.accounts.clone())
}

fn write_list_accounts_cache(accounts: &[Account]) {
    if let Ok(mut cache) = LIST_ACCOUNTS_CACHE.lock() {
        *cache = Some(ListAccountsCacheEntry {
            cached_at: Instant::now(),
            accounts: accounts.to_vec(),
        });
    }
}

fn deserialize_account_from_storage(
    account_path: &PathBuf,
    content: &str,
) -> Result<Account, String> {
    use sha2::{Digest, Sha256};

    let account = match decode_account_storage_snapshot(content) {
        Ok(decoded) => decoded,
        Err(original_error) => {
            let backup_path = account_path.with_extension("json.bak");
            let backup = match fs::read_to_string(&backup_path) {
                Ok(backup) => backup,
                Err(_) => return Err(original_error),
            };
            // 必须先解密校验备份与当前文件名对应，避免误恢复其他账号的数据
            let decoded = match decode_account_storage_snapshot(&backup) {
                Ok(decoded)
                    if account_path.file_stem().and_then(|name| name.to_str())
                        == Some(decoded.id.as_str()) =>
                {
                    decoded
                }
                _ => return Err(original_error),
            };
            let restored = modules::atomic_write::restore_string_atomic_if_hash_matches(
                account_path,
                Sha256::digest(content.as_bytes()).into(),
                &backup,
            )?;
            if restored {
                modules::logger::log_warn(&format!(
                    "[Antigravity Account] 已从验证过的备份恢复账号: path={}",
                    account_path.display()
                ));
                decoded
            } else {
                // 若并发写入已胜出，直接读取最新文件而不覆盖
                let fresh = fs::read_to_string(account_path)
                    .map_err(|error| format!("重新读取账号数据失败: {error}"))?;
                decode_account_storage_snapshot(&fresh)?
            }
        }
    };
    Ok(account)
}

fn decode_account_storage_snapshot(content: &str) -> Result<Account, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut value = serde_json::from_str::<serde_json::Value>(content)
        .map_err(|e| format!("解析账号数据失败: {}", e))?;
    if value.get("ciphertext").is_some() {
        return modules::secure_account_storage::deserialize_encrypted_snapshot(content);
    }
    // 兼容历史明文详情与仅 token 加密的详情
    if value.get("token").is_none() {
        let encrypted = value
            .get("token_encrypted")
            .cloned()
            .ok_or_else(|| "账号数据缺少 token".to_string())?;
        let envelope = serde_json::from_value::<EncryptedTokenEnvelope>(encrypted)
            .map_err(|e| format!("解析账号 token 密文失败: {}", e))?;
        let token = decrypt_legacy_token_envelope(&envelope)?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "token".to_string(),
                serde_json::to_value(token).map_err(|e| format!("还原账号 token 失败: {}", e))?,
            );
        }
    }

    if let Some(object) = value.as_object_mut() {
        object.remove("token_encrypted");
    }

    serde_json::from_value::<Account>(value).map_err(|e| format!("解析账号数据失败: {}", e))
}

/// 获取统一数据目录路径（收口至 `modules::data_paths::get_data_dir`）
pub fn get_data_dir() -> Result<PathBuf, String> {
    modules::data_paths::get_data_dir()
}

/// 获取账号目录路径
pub fn get_accounts_dir() -> Result<PathBuf, String> {
    let data_dir = get_data_dir()?;
    let accounts_dir = data_dir.join(ACCOUNTS_DIR);

    if !accounts_dir.exists() {
        fs::create_dir_all(&accounts_dir).map_err(|e| format!("创建账号目录失败: {}", e))?;
    }

    Ok(accounts_dir)
}

fn repair_account_index_from_details_unlocked(reason: &str) -> Result<Option<AccountIndex>, String> {
    let index_path = get_data_dir()?.join(ACCOUNTS_INDEX);
    let accounts_dir = get_accounts_dir()?;
    let report = crate::modules::account_index_repair::load_accounts_from_details(
        &accounts_dir,
        |account_id| load_account(account_id).ok(),
    )?;

    if !report.failed_ids.is_empty() {
        modules::logger::log_warn(&format!(
            "账号详情目录中存在 {} 个无法读取/解密的文件（如 {:?}），触发熔断：禁止用残缺子集覆写 accounts.json",
            report.failed_ids.len(),
            report.failed_ids.first()
        ));
        return Err(format!(
            "检测到 {} 个账号详情文件无法读取或解密，为保护原索引已中止自动重建",
            report.failed_ids.len()
        ));
    }

    let mut accounts = report.accounts;
    if accounts.is_empty() {
        return Ok(None);
    }

    crate::modules::account_index_repair::sort_accounts_by_recency(
        &mut accounts,
        |account| account.last_used,
        |account| account.created_at,
        |account| account.id.as_str(),
    );

    let mut index = AccountIndex::new();
    index.accounts = accounts
        .iter()
        .map(|account| AccountSummary {
            id: account.id.clone(),
            email: account.email.clone(),
            name: account.name.clone(),
            created_at: account.created_at,
            last_used: account.last_used,
        })
        .collect();
    index.current_account_id = None;

    let backup_path = crate::modules::account_index_repair::backup_existing_index(&index_path)
        .unwrap_or_else(|err| {
            modules::logger::log_warn(&format!(
                "自动修复账号索引前备份失败，继续尝试重建: path={}, error={}",
                index_path.display(),
                err
            ));
            None
        });

    if let Err(err) = save_account_index(&index) {
        modules::logger::log_warn(&format!(
            "自动修复账号索引保存失败，将以内存结果继续运行: reason={}, recovered_accounts={}, error={}",
            reason,
            index.accounts.len(),
            err
        ));
    }

    modules::logger::log_warn(&format!(
        "检测到账号索引异常，已根据详情文件自动重建: reason={}, recovered_accounts={}, backup_path={}",
        reason,
        index.accounts.len(),
        backup_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "-".to_string())
    ));

    Ok(Some(index))
}

/// 内部加载账号索引（调用方必须已持有 `ACCOUNT_INDEX_LOCK`）
fn load_account_index_unlocked() -> Result<AccountIndex, String> {
    let data_dir = get_data_dir()?;
    let index_path = data_dir.join(ACCOUNTS_INDEX);

    if !index_path.exists() {
        if let Some(index) = repair_account_index_from_details_unlocked("索引文件不存在")? {
            return Ok(index);
        }
        return Ok(AccountIndex::new());
    }

    let content =
        fs::read_to_string(&index_path).map_err(|e| format!("读取账号索引失败: {}", e))?;

    if content.trim().is_empty() {
        if let Some(index) = repair_account_index_from_details_unlocked("索引文件为空")? {
            return Ok(index);
        }
        return Ok(AccountIndex::new());
    }

    match crate::modules::atomic_write::parse_json_with_auto_restore::<AccountIndex>(
        &index_path,
        &content,
    ) {
        Ok(index) => {
            if index.accounts.is_empty() {
                if let Some(repaired) =
                    repair_account_index_from_details_unlocked("索引账号列表为空")?
                {
                    return Ok(repaired);
                }
            }
            Ok(index)
        }
        Err(e) => {
            if let Some(index) = repair_account_index_from_details_unlocked("索引文件损坏")? {
                return Ok(index);
            }
            Err(crate::error::file_corrupted_error(
                ACCOUNTS_INDEX,
                &index_path.to_string_lossy(),
                &e.to_string(),
            ))
        }
    }
}

/// 加载账号索引（并发安全，内部加锁保护修复与读盘）
pub fn load_account_index() -> Result<AccountIndex, String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取账号索引锁失败: {}", e))?;
    load_account_index_unlocked()
}

/// 保存账号索引
pub fn save_account_index(index: &AccountIndex) -> Result<(), String> {
    let data_dir = get_data_dir()?;
    let index_path = data_dir.join(ACCOUNTS_INDEX);

    let content =
        serde_json::to_string_pretty(index).map_err(|e| format!("序列化账号索引失败: {}", e))?;

    crate::modules::atomic_write::write_string_atomic(&index_path, &content)
        .map_err(|e| format!("写入账号索引失败: {}", e))?;
    invalidate_list_accounts_cache();
    Ok(())
}

/// 加载账号数据
pub fn load_account(account_id: &str) -> Result<Account, String> {
    let accounts_dir = get_accounts_dir()?;
    let account_path = accounts_dir.join(format!("{}.json", account_id));

    if !account_path.exists() {
        return Err(format!("账号不存在: {}", account_id));
    }

    let content =
        fs::read_to_string(&account_path).map_err(|e| format!("读取账号数据失败: {}", e))?;

    let mut account = deserialize_account_from_storage(&account_path, &content)
        .map_err(|error| format!("{error} (account file: {account_id}.json)"))?;
    if account.token.project_id.as_deref() == Some("aicode-consumers") {
        account.token.project_id = None;
    }
    if let Some(ref mut q) = account.quota {
        if q.project_id.as_deref() == Some("aicode-consumers") {
            q.project_id = None;
        }
    }
    // 若账号没有真实 project_id，仅清洗掉历史残留的 is_gcp_tos=true 假标记，保留已确认的个人号 Some(false)
    if account.token.project_id.is_none() && account.token.is_gcp_tos == Some(true) {
        account.token.is_gcp_tos = None;
    }
    if let Some(ref mut q) = account.quota {
        if q.project_id.is_none() && q.is_gcp_tos == Some(true) {
            q.is_gcp_tos = None;
        }
        modules::quota::reconcile_summary_buckets_with_models(q);
    }
    // 若账号已有可用模型配额，但残留了由 retrieveUserQuotaSummary 产生的假性 SUBSCRIPTION_REQUIRED 错误，自动修复
    if let Some(ref q) = account.quota {
        if !q.models.is_empty() {
            let is_spurious = account
                .quota_error
                .as_ref()
                .map(|e| {
                    e.reason.as_deref() == Some("SUBSCRIPTION_REQUIRED")
                        || e.message.contains("valid license")
                })
                .unwrap_or(false);
            if is_spurious {
                account.quota_error = None;
                if account.disabled_reason.as_deref() == Some("subscription_required") {
                    account.disabled_reason = None;
                    if account.disabled {
                        account.disabled = false;
                        account.disabled_at = None;
                    }
                }
            }
        }
    }
    // 同步：若 quota_error 明确要求网页验证，确保 disabled_reason 同步为 verification_required
    if account.disabled_reason.is_none() {
        if let Some(ref err) = account.quota_error {
            if err.reason.as_deref() == Some("VALIDATION_REQUIRED")
                || err.validation_url.is_some()
                || err.message.contains("Verify your account")
            {
                account.disabled_reason = Some("verification_required".to_string());
            }
        }
    }
    Ok(account)
}

/// 保存账号数据
pub fn save_account(account: &Account) -> Result<(), String> {
    let accounts_dir = get_accounts_dir()?;
    let account_path = accounts_dir.join(format!("{}.json", account.id));

    crate::modules::secure_account_storage::write_account_preserving_switch_time(
        &account_path, "antigravity", account)?;
    invalidate_list_accounts_cache();
    Ok(())
}

fn normalize_optional_note_value(value: String) -> Option<String> {
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// 更新账号手动身份标签（Ultra / Pro / Pixel / Edu / Free）
pub fn update_account_preferences(
    account_id: &str,
    custom_label: Option<String>,
) -> Result<Account, String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut account = load_account(account_id)?;
    if let Some(raw_label) = custom_label {
        let trimmed = raw_label.trim();
        if trimmed.is_empty() {
            account.custom_label = None;
        } else {
            let normalized = modules::quota::normalize_custom_label(Some(trimmed))
                .ok_or_else(|| format!("不支持的账号标签: {}", trimmed))?;
            account.custom_label = Some(normalized.to_string());
        }
    }
    save_account(&account)?;
    Ok(account)
}

/// 更新账号手动启用状态（当前正在使用的活跃账号不可停用）
pub fn set_account_enabled(account_id: &str, enabled: bool) -> Result<Account, String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let index = load_account_index_unlocked()?;
    if !enabled && index.current_account_id.as_deref() == Some(account_id) {
        return Err("当前正在使用的账号无法停用".to_string());
    }
    let mut account = load_account(account_id)?;
    account.enabled = enabled;
    save_account(&account)?;
    Ok(account)
}

/// 列出所有账号
pub fn list_accounts() -> Result<Vec<Account>, String> {
    if let Some(accounts) = read_list_accounts_cache() {
        return Ok(accounts);
    }

    let _load_guard = LIST_ACCOUNTS_LOAD_LOCK
        .lock()
        .map_err(|e| format!("获取账号列表锁失败: {}", e))?;

    if let Some(accounts) = read_list_accounts_cache() {
        return Ok(accounts);
    }

    let index = load_account_index()?;
    let mut accounts = Vec::new();

    for summary in &index.accounts {
        match load_account(&summary.id) {
            Ok(account) => {
                accounts.push(account);
            }
            Err(e) => {
                modules::logger::log_error(&format!("加载账号失败: {}", e));
            }
        }
    }

    if !index.accounts.is_empty() && accounts.is_empty() {
        return Err(format!(
            "账号索引中有 {} 个账号，但详情文件均无法读取；已保留前端缓存，请从账号备份或本地账号文件恢复。",
            index.accounts.len()
        ));
    }

    write_list_accounts_cache(&accounts);
    Ok(accounts)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

fn is_strict_account_identity_match(existing: &Account, email: &str, token: &TokenData) -> bool {
    if let Some(session_id) = non_empty(token.session_id.as_deref()) {
        if non_empty(existing.token.session_id.as_deref()) == Some(session_id) {
            return true;
        }
    }

    if let Some(refresh_token) = non_empty(Some(token.refresh_token.as_str())) {
        if non_empty(Some(existing.token.refresh_token.as_str())) == Some(refresh_token) {
            return true;
        }
    }

    if existing.email.eq_ignore_ascii_case(email) {
        if let Some(project_id) = non_empty(token.project_id.as_deref()) {
            if non_empty(existing.token.project_id.as_deref()) == Some(project_id) {
                return true;
            }
        }
    }

    false
}

/// 生成基于邮箱的确定性账号存储 ID（与 Codex 等平台对齐）
pub fn build_account_storage_id(email: &str) -> String {
    let seed = email.trim().to_lowercase();
    format!("antigravity_{:x}", md5::compute(seed.as_bytes()))
}

fn find_matching_account_id(
    index: &AccountIndex,
    email: &str,
    token: &TokenData,
) -> Result<Option<String>, String> {
    let normalized_email = email.trim();
    let generated_id = build_account_storage_id(normalized_email);
    let mut email_matches: Vec<Account> = Vec::new();

    for summary in &index.accounts {
        if summary.id == generated_id {
            return Ok(Some(summary.id.clone()));
        }

        let existing = match load_account(&summary.id) {
            Ok(account) => account,
            Err(err) => {
                modules::logger::log_warn(&format!(
                    "账号匹配时跳过损坏账号文件: id={}, error={}",
                    summary.id, err
                ));
                continue;
            }
        };

        if is_strict_account_identity_match(&existing, normalized_email, token) {
            return Ok(Some(existing.id));
        }

        if existing.email.trim().eq_ignore_ascii_case(normalized_email) {
            email_matches.push(existing);
        }
    }

    if email_matches.len() == 1 {
        modules::logger::log_info(&format!(
            "账号匹配走单邮箱覆盖路径: email={}, id={}",
            normalized_email, email_matches[0].id
        ));
        return Ok(Some(email_matches.remove(0).id));
    }

    if email_matches.len() > 1 {
        if let Some(target) = email_matches.iter().find(|acc| acc.pending_oauth) {
            return Ok(Some(target.id.clone()));
        }
        let target_pid = non_empty(token.project_id.as_deref());
        if let Some(pid) = target_pid {
            if let Some(target) = email_matches
                .iter()
                .find(|acc| non_empty(acc.token.project_id.as_deref()) == Some(pid))
            {
                return Ok(Some(target.id.clone()));
            }
        }
        let mut sorted = email_matches;
        sorted.sort_by_key(|acc| (acc.disabled, std::cmp::Reverse(acc.last_used)));
        if let Some(best) = sorted.first() {
            return Ok(Some(best.id.clone()));
        }
    }

    Ok(None)
}

pub fn create_pending_oauth_account(
    email: String,
    note: Option<String>,
) -> Result<Account, String> {
    let email = email.trim().to_string();
    if email.is_empty() || !email.contains('@') {
        return Err("账号邮箱不能为空或格式无效".to_string());
    }
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut index = load_account_index_unlocked()?;
    let target_id = build_account_storage_id(&email);
    let existing_id = index
        .accounts
        .iter()
        .find(|item| item.email.trim().eq_ignore_ascii_case(&email))
        .map(|item| item.id.clone());

    let mut account = if let Some(id) = existing_id {
        let mut account = load_account(&id)?;
        account.email = email.clone();
        account
    } else {
        let mut account = Account::new(
            target_id,
            email.clone(),
            TokenData::new(String::new(), String::new(), 0, Some(email), None, None),
        );
        account.pending_oauth = true;
        account
    };

    if let Some(value) = note {
        account.notes = normalize_optional_note_value(value);
    }
    account.update_last_used();

    save_account(&account)?;
    if let Some(item) = index.accounts.iter_mut().find(|item| item.id == account.id) {
        item.email = account.email.clone();
        item.name = account.name.clone();
        item.last_used = account.last_used;
    } else {
        index.accounts.push(AccountSummary {
            id: account.id.clone(),
            email: account.email.clone(),
            name: account.name.clone(),
            created_at: account.created_at,
            last_used: account.last_used,
        });
    }
    save_account_index(&index)?;

    Ok(account)
}

/// 添加或更新账号
pub fn upsert_account(
    email: String,
    name: Option<String>,
    token: TokenData,
) -> Result<Account, String> {
    upsert_account_full(email, name, token, None, None, None, false)
}

/// 添加或更新账号（支持一并写入初始配额、标签、备注以及设为当前活跃热账号）
pub fn upsert_account_full(
    email: String,
    name: Option<String>,
    token: TokenData,
    initial_quota: Option<QuotaData>,
    custom_label: Option<String>,
    notes: Option<String>,
    set_as_current: bool,
) -> Result<Account, String> {
    let email = email.trim().to_string();
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut index = load_account_index_unlocked()?;
    let existing_account_id = index
        .accounts
        .iter()
        .filter_map(|summary| load_account(&summary.id).ok())
        .find(|account| account.pending_oauth && account.email.trim().eq_ignore_ascii_case(&email))
        .map(|account| account.id)
        .or(find_matching_account_id(&index, &email, &token)?)
        .or_else(|| {
            index
                .accounts
                .iter()
                .find(|s| s.email.trim().eq_ignore_ascii_case(&email))
                .map(|s| s.id.clone())
        });

    let mut account = if let Some(account_id) = existing_account_id {
        let mut account = load_account(&account_id)?;
        let mut next_token = token;
        if next_token.project_id.is_none() {
            next_token.project_id = account.token.project_id.clone();
        }
        if next_token.project_id == account.token.project_id && next_token.is_gcp_tos.is_none() {
            next_token.is_gcp_tos = account.token.is_gcp_tos;
        }
        if next_token.refresh_token == account.token.refresh_token && next_token.id_token.is_none()
        {
            next_token.id_token = account.token.id_token.clone();
        }
        if next_token.session_id.is_none() {
            next_token.session_id = account.token.session_id.clone();
        }
        account.token = next_token;
        account.email = email.clone();
        if account.disabled {
            account.clear_disabled();
        } else if account.disabled_reason.as_deref() == Some("verification_required") {
            account.disabled_reason = None;
        }
        account.quota_error = None;
        account.update_last_used();
        account
    } else {
        Account::new(build_account_storage_id(&email), email.clone(), token)
    };
    account.pending_oauth = false;
    if name.is_some() {
        account.name = name;
    }
    if let Some(quota) = initial_quota {
        account.update_quota(quota);
    }
    if let Some(label) = custom_label {
        if let Some(normalized) = modules::quota::normalize_custom_label(Some(&label)) {
            account.custom_label = Some(normalized.to_string());
        }
    }
    if let Some(note_val) = notes {
        if let Some(cleaned) = normalize_optional_note_value(note_val) {
            account.notes = Some(cleaned);
        }
    }
    if set_as_current {
        account.last_switched_at = Some(account.last_used);
    }
    save_account(&account)?;
    if let Some(summary) = index.accounts.iter_mut().find(|item| item.id == account.id) {
        summary.email = account.email.clone();
        summary.name = account.name.clone();
        summary.last_used = account.last_used;
    } else {
        index.accounts.push(AccountSummary {
            id: account.id.clone(),
            email: account.email.clone(),
            name: account.name.clone(),
            created_at: account.created_at,
            last_used: account.last_used,
        });
    }
    if set_as_current || index.current_account_id.is_none() {
        index.current_account_id = Some(account.id.clone());
    }
    save_account_index(&index)?;
    Ok(account)
}

/// 删除账号
pub fn delete_account(account_id: &str) -> Result<(), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut index = load_account_index_unlocked()?;

    let original_len = index.accounts.len();
    index.accounts.retain(|s| s.id != account_id);

    if index.accounts.len() == original_len {
        return Err(format!("找不到账号 ID: {}", account_id));
    }

    if index.current_account_id.as_deref() == Some(account_id) {
        index.current_account_id = None;
    }

    save_account_index(&index)?;

    let accounts_dir = get_accounts_dir()?;
    let account_path = accounts_dir.join(format!("{}.json", account_id));

    if account_path.exists() {
        crate::modules::atomic_write::remove_file_locked(&account_path)
            .map_err(|e| format!("删除账号文件失败: {}", e))?;
    }

    Ok(())
}

/// 重新排序账号列表
pub fn reorder_accounts(account_ids: &[String]) -> Result<(), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut index = load_account_index_unlocked()?;

    let id_to_summary: std::collections::HashMap<_, _> = index
        .accounts
        .iter()
        .map(|s| (s.id.clone(), s.clone()))
        .collect();

    let mut new_accounts = Vec::new();
    for id in account_ids {
        if let Some(summary) = id_to_summary.get(id) {
            new_accounts.push(summary.clone());
        }
    }

    for summary in &index.accounts {
        if !account_ids.contains(&summary.id) {
            new_accounts.push(summary.clone());
        }
    }

    index.accounts = new_accounts;

    save_account_index(&index)
}

/// 获取当前账号 ID
pub fn get_current_account_id() -> Result<Option<String>, String> {
    let index = load_account_index()?;
    Ok(index.current_account_id)
}

/// 获取当前激活账号
pub fn get_current_account() -> Result<Option<Account>, String> {
    if let Some(id) = get_current_account_id()? {
        let account = load_account(&id)?;
        Ok(Some(account))
    } else {
        Ok(None)
    }
}

/// 更新账号配额（加索引写锁防与切号/备注并发丢更新）
pub fn update_account_quota(account_id: &str, mut quota: QuotaData) -> Result<(), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut account = load_account(account_id)?;
    modules::quota::preserve_failed_quota_summary(&mut quota, account.quota.as_ref());

    // 容错：如果新获取的 models 为空，但之前有数据，保留原来的 models
    if quota.models.is_empty() {
        if let Some(ref existing_quota) = account.quota {
            if !existing_quota.models.is_empty()
                && !quota.is_forbidden
                && !existing_quota.is_forbidden
                && existing_quota.project_id == quota.project_id
                && existing_quota.subscription_tier == quota.subscription_tier
            {
                modules::logger::log_warn(&format!(
                    "⚠️ 新配额 models 为空，保留原有 {} 个模型数据",
                    existing_quota.models.len()
                ));
                // 只更新非 models 字段（subscription_tier, is_forbidden 等）
                let mut merged_quota = existing_quota.clone();
                merged_quota.subscription_tier = quota.subscription_tier.clone();
                merged_quota.is_forbidden = quota.is_forbidden;
                merged_quota.last_updated = quota.last_updated;
                if quota.has_paid_pro_lock.is_some() {
                    merged_quota.has_paid_pro_lock = quota.has_paid_pro_lock;
                }
                merged_quota.quota_summary_stale = true;
                merged_quota.quota_summary_updated_at =
                    existing_quota.quota_summary_updated_at.or_else(|| {
                        (!existing_quota.quota_summary_stale).then_some(existing_quota.last_updated)
                    });
                account.update_quota(merged_quota);
                save_account(&account)?;
                return Ok(());
            }
        }
    }

    account.update_quota(quota);
    save_account(&account)?;
    Ok(())
}

fn same_oauth_credentials(left: &TokenData, right: &TokenData) -> bool {
    left.access_token == right.access_token
        && left.refresh_token == right.refresh_token
        && left.expiry_timestamp == right.expiry_timestamp
        && left.id_token == right.id_token
        && left.oauth_client_key == right.oauth_client_key
}

fn merge_quota_refresh_state(
    account: &mut Account,
    expected_token: &TokenData,
) -> crate::error::AppResult<()> {
    use crate::error::AppError;

    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|error| AppError::Account(error.to_string()))?;
    let mut latest = load_account(&account.id).map_err(AppError::Account)?;
    if !same_oauth_credentials(&latest.token, expected_token) {
        return Err(AppError::Account(
            "Antigravity OAuth credentials changed during quota refresh".to_owned(),
        ));
    }
    if latest.token.project_id != expected_token.project_id {
        account.token.project_id = latest.token.project_id.clone();
    }
    if latest.token.is_gcp_tos != expected_token.is_gcp_tos {
        account.token.is_gcp_tos = latest.token.is_gcp_tos;
    }
    latest.token = account.token.clone();
    latest.quota_error = account.quota_error.clone();
    latest.disabled = account.disabled;
    latest.disabled_at = account.disabled_at;
    latest.disabled_reason = account.disabled_reason.clone();
    save_account(&latest).map_err(AppError::Account)?;
    *account = latest;
    Ok(())
}

/// 配额查询，并在查询前确保 Token 有效
/// skip_cache: 是否跳过缓存，单个账号刷新应传 true
pub async fn fetch_quota_with_fresh_token(
    account: &mut Account,
    skip_cache: bool,
) -> crate::error::AppResult<QuotaData> {
    use crate::error::AppError;
    use crate::modules::oauth;

    let mut expected_token = account.token.clone();
    let token = match oauth::ensure_fresh_token(&expected_token).await {
        Ok(t) => t,
        Err(e) => {
            if e.contains("invalid_grant") {
                account.disabled = true;
                account.disabled_at = Some(chrono::Utc::now().timestamp());
                account.disabled_reason = Some(format!("invalid_grant: {}", e));
            }
            account.quota_error = Some(QuotaErrorInfo {
                code: None,
                message: format!("OAuth error: {}", e),
                reason: if e.contains("invalid_grant") {
                    Some("invalid_grant".to_string())
                } else {
                    None
                },
                validation_url: None,
                timestamp: chrono::Utc::now().timestamp(),
            });
            merge_quota_refresh_state(account, &expected_token)?;
            return Err(AppError::OAuth(e));
        }
    };

    if !same_oauth_credentials(&token, &expected_token) {
        account.token = token;
        merge_quota_refresh_state(account, &expected_token)?;
        expected_token = account.token.clone();
    }

    let (metadata, result) =
        modules::quota::fetch_quota_for_token(&account.token, &account.email, skip_cache).await;
    // loadCodeAssist and the quota endpoints are separate requests. Persist any
    // project data it returned even if fetching model quotas subsequently failed.
    apply_project_metadata(&mut account.token, &metadata);
    match result {
        Ok(payload) => {
            // 配额获取成功，Token 有效
            // 只解除 invalid_grant 类禁用，其他（verification_required / tos_violation / unknown）不解除
            if account.is_invalid_grant_disabled() {
                modules::logger::log_info(&format!(
                    "账号配额获取成功，自动解除禁用状态: {}",
                    account.email
                ));
                account.clear_disabled();
            }
            let is_stale = payload.quota.quota_summary_stale;
            if let Some(ref err) = payload.error {
                account.quota_error = Some(QuotaErrorInfo {
                    code: err.code,
                    message: err.message.clone(),
                    reason: err.reason.clone(),
                    validation_url: err.validation_url.as_deref().map(|u| {
                        crate::modules::quota::format_google_validation_url(u, &account.email)
                    }),
                    timestamp: chrono::Utc::now().timestamp(),
                });

                if err.reason.as_deref() == Some("VALIDATION_REQUIRED")
                    || err.message.contains("Verify your account")
                {
                    modules::logger::log_warn(&format!(
                        "账号需要重新授权/验证 (VALIDATION_REQUIRED): {}",
                        account.email
                    ));
                    account.disabled_reason = Some("verification_required".to_string());
                } else if err.reason.as_deref() == Some("SUBSCRIPTION_REQUIRED") {
                    modules::logger::log_warn(&format!(
                        "账号需要有效订阅 (SUBSCRIPTION_REQUIRED): {}",
                        account.email
                    ));
                    account.disabled_reason = Some("subscription_required".to_string());
                }
            } else if !is_stale {
                account.quota_error = None;
                // 配额获取成功且无部分错误，且非历史缓存兜底，如果之前是 verification_required / subscription_required，自动解除
                if account.disabled_reason.as_deref() == Some("verification_required")
                    || account.disabled_reason.as_deref() == Some("subscription_required")
                {
                    modules::logger::log_info(&format!(
                        "账号配额获取成功，自动解除状态: email={}, reason={:?}",
                        account.email, account.disabled_reason
                    ));
                    account.disabled_reason = None;
                    if account.disabled {
                        account.disabled = false;
                        account.disabled_at = None;
                    }
                }
            }

            merge_quota_refresh_state(account, &expected_token)?;
            Ok(payload.quota)
        }
        Err(err) => {
            let err_msg = err.to_string();
            let mut reason: Option<String> = None;
            if err_msg.contains("Verify your account") {
                reason = Some("VALIDATION_REQUIRED".to_string());
                account.disabled_reason = Some("verification_required".to_string());
            } else if err_msg.contains("invalid_grant") {
                reason = Some("invalid_grant".to_string());
            }
            account.quota_error = Some(QuotaErrorInfo {
                code: None,
                message: err_msg,
                reason,
                validation_url: None,
                timestamp: chrono::Utc::now().timestamp(),
            });
            merge_quota_refresh_state(account, &expected_token)?;
            Err(err)
        }
    }
}

pub(crate) fn commit_switched_account(account_id: &str) -> Result<Account, String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|error| error.to_string())?;
    let mut index = load_account_index_unlocked()?;
    let mut account = load_account(account_id)?;
    account.enabled = true;
    account.update_last_used();
    account.last_switched_at = Some(account.last_used);
    save_account(&account)?;
    index.current_account_id = Some(account_id.to_string());
    save_account_index(&index)?;
    Ok(account)
}

/// 恢复原当前激活账号 ID（原生登录捕获取消回滚使用）
pub(crate) fn restore_current_account_id(current_id: Option<String>) -> Result<(), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|error| error.to_string())?;
    let mut index = load_account_index_unlocked()?;
    index.current_account_id = current_id;
    save_account_index(&index)
}

/// 准备账号注入：确保已启用且 Token 新鲜并补齐必要元数据后落盘
pub async fn prepare_account_for_injection(account_id: &str) -> Result<Account, String> {
    let account_id = account_id.to_owned();
    let mut account = {
        let account_id = account_id.clone();
        tokio::task::spawn_blocking(move || load_account(&account_id))
            .await
            .map_err(|error| error.to_string())??
    };
    if !account.enabled {
        return Err(format!(
            "账号 {} 当前未启用，请先在 AgyKit 主面板开启启用圆点后再切换",
            account.email
        ));
    }
    let original_token = account.token.clone();
    let fresh_token = modules::oauth::ensure_fresh_token(&original_token)
        .await
        .map_err(|e| format!("Token 刷新失败: {}", e))?;
    let refreshed = !same_oauth_credentials(&fresh_token, &original_token);
    account.token = fresh_token;
    let mut token_changed = refreshed;

    // 仅对从未获取过配额的新账号或标记为 GCP 却缺失 project_id 的账号执行探测，避免每次切个人号重复阻塞 3~6s
    let needs_probe = (account.token.is_gcp_tos.is_none() && account.quota.is_none())
        || (account.token.is_gcp_tos == Some(true) && account.token.project_id.is_none());
    if needs_probe {
        modules::logger::log_info(&format!(
            "[Account] 首次切号补齐 GCP ToS / ProjectId 元数据探测: {}",
            account.email
        ));
        let meta =
            modules::quota::fetch_project_metadata_for_token(&account.token, &account.email).await;
        token_changed |= apply_project_metadata(&mut account.token, &meta);
        if account.token.project_id.is_none() && account.token.is_gcp_tos.is_none() {
            account.token.is_gcp_tos = Some(false);
            token_changed = true;
        }
    }

    tokio::task::spawn_blocking(move || {
        let _lock = ACCOUNT_INDEX_LOCK
            .lock()
            .map_err(|error| error.to_string())?;
        let mut latest = load_account(&account_id)?;
        if token_changed && same_oauth_credentials(&latest.token, &original_token) {
            if refreshed {
                latest.token.access_token = account.token.access_token;
                latest.token.refresh_token = account.token.refresh_token;
                latest.token.expires_in = account.token.expires_in;
                latest.token.expiry_timestamp = account.token.expiry_timestamp;
                latest.token.oauth_client_key = account.token.oauth_client_key;
                latest.token.id_token = account.token.id_token;
            }
            if latest.token.project_id == original_token.project_id {
                latest.token.project_id = account.token.project_id;
            }
            if latest.token.is_gcp_tos == original_token.is_gcp_tos {
                latest.token.is_gcp_tos = account.token.is_gcp_tos;
            }
            save_account(&latest)?;
        }
        Ok(latest)
    })
    .await
    .map_err(|error| error.to_string())?
}

fn apply_project_metadata(
    token: &mut TokenData,
    metadata: &modules::quota::ProjectMetadataResult,
) -> bool {
    let mut changed = false;
    if let Some(project_id) = metadata.project_id.as_deref().map(str::trim) {
        if !project_id.is_empty()
            && project_id != "aicode-consumers"
            && token.project_id.as_deref() != Some(project_id)
        {
            token.project_id = Some(project_id.to_owned());
            changed = true;
        }
    }
    if let Some(is_gcp_tos) = metadata.is_gcp_tos {
        if token.is_gcp_tos != Some(is_gcp_tos) {
            token.is_gcp_tos = Some(is_gcp_tos);
            changed = true;
        }
    }
    changed
}

