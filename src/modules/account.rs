use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::models::{Account, AccountIndex, AccountSummary, QuotaData, TokenData};
use crate::modules;

static ACCOUNT_INDEX_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));
// 主界面、Hook、Telegram 与自动切号共用同一把互斥信号量，防止并发切号竞态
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

#[derive(Clone)]
struct ListAccountsCacheEntry {
    cached_at: Instant,
    accounts: Vec<Account>,
    current_account_id: Option<String>,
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

fn read_cached_current_account_id() -> Option<Option<String>> {
    let Ok(cache) = LIST_ACCOUNTS_CACHE.lock() else {
        return None;
    };
    let entry = cache.as_ref()?;
    if entry.cached_at.elapsed() > Duration::from_millis(LIST_ACCOUNTS_CACHE_TTL_MS) {
        return None;
    }
    Some(entry.current_account_id.clone())
}

fn read_cached_current_account() -> Option<Option<Account>> {
    let Ok(cache) = LIST_ACCOUNTS_CACHE.lock() else {
        return None;
    };
    let entry = cache.as_ref()?;
    if entry.cached_at.elapsed() > Duration::from_millis(LIST_ACCOUNTS_CACHE_TTL_MS) {
        return None;
    }
    match entry.current_account_id.as_deref() {
        None => Some(None),
        Some(cid) => entry
            .accounts
            .iter()
            .find(|a| a.id == cid)
            .cloned()
            .map(Some),
    }
}

fn write_list_accounts_cache(accounts: &[Account], current_account_id: Option<String>) {
    if let Ok(mut cache) = LIST_ACCOUNTS_CACHE.lock() {
        *cache = Some(ListAccountsCacheEntry {
            cached_at: Instant::now(),
            accounts: accounts.to_vec(),
            current_account_id,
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
    let value = serde_json::from_str::<serde_json::Value>(content)
        .map_err(|e| format!("解析账号数据失败: {}", e))?;
    if value.get("ciphertext").is_some() {
        return modules::secure_account_storage::deserialize_encrypted_snapshot(content);
    }
    serde_json::from_value::<Account>(value).map_err(|e| format!("解析账号数据失败: {}", e))
}

/// 获取统一数据目录路径（收口至 `modules::data_paths::get_data_dir`）
fn get_data_dir() -> Result<PathBuf, String> {
    modules::data_paths::get_data_dir()
}

/// 获取账号目录路径
fn get_accounts_dir() -> Result<PathBuf, String> {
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
fn load_account_index() -> Result<AccountIndex, String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取账号索引锁失败: {}", e))?;
    load_account_index_unlocked()
}

/// 保存账号索引
fn save_account_index(index: &AccountIndex) -> Result<(), String> {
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
    Ok(account)
}

/// 保存账号数据
fn save_account(account: &Account) -> Result<(), String> {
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

/// 一键启用全部停用账号，返回 `(本次新启用数, 总账号数)`
pub fn enable_all_accounts() -> Result<(usize, usize), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let index = load_account_index_unlocked()?;
    let total = index.accounts.len();
    let mut newly_enabled = 0usize;
    for summary in &index.accounts {
        let mut account = load_account(&summary.id)?;
        if !account.enabled {
            account.enabled = true;
            save_account(&account)?;
            newly_enabled += 1;
        }
    }
    Ok((newly_enabled, total))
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

    write_list_accounts_cache(&accounts, index.current_account_id.clone());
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
        sorted.sort_by_key(|acc| std::cmp::Reverse(acc.last_used));
        if let Some(best) = sorted.first() {
            return Ok(Some(best.id.clone()));
        }
    }

    Ok(None)
}

/// 添加或更新账号（支持一并写入初始配额、标签、备注、启用状态以及设为当前活跃热账号）
#[allow(clippy::too_many_arguments)]
pub fn upsert_account_full(
    email: String,
    name: Option<String>,
    token: TokenData,
    initial_quota: Option<QuotaData>,
    custom_label: Option<String>,
    notes: Option<String>,
    enabled: Option<bool>,
    set_as_current: bool,
) -> Result<Account, String> {
    let email = email.trim().to_string();
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut index = load_account_index_unlocked()?;
    let existing_account_id = find_matching_account_id(&index, &email, &token)?.or_else(|| {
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
        account.update_last_used();
        account
    } else {
        Account::new(build_account_storage_id(&email), email.clone(), token)
    };
    if let Some(en) = enabled {
        account.enabled = en;
    }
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
        account.enabled = true;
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
    if set_as_current {
        index.current_account_id = Some(account.id.clone());
    }
    save_account_index(&index)?;
    Ok(account)
}

/// 删除账号（同步清理详情主文件与 `.json.bak` 残留密文快照）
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
    let backup_path = accounts_dir.join(format!("{}.json.bak", account_id));
    if let Err(err) = crate::modules::atomic_write::remove_file_locked(&backup_path) {
        modules::logger::log_warn(&format!(
            "[Account] 删除账号备份残留失败: path={}, err={}",
            backup_path.display(),
            err
        ));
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

/// 获取当前账号 ID（优先命中 2.5s 内存缓存，避免高频重复读盘）
pub fn get_current_account_id() -> Result<Option<String>, String> {
    if let Some(cached) = read_cached_current_account_id() {
        return Ok(cached);
    }
    let index = load_account_index()?;
    Ok(index.current_account_id)
}

/// 获取当前激活账号（优先命中 2.5s 内存缓存，避免重复读索引与二次解密）
pub fn get_current_account() -> Result<Option<Account>, String> {
    if let Some(cached) = read_cached_current_account() {
        return Ok(cached);
    }
    if let Some(id) = get_current_account_id()? {
        let account = load_account(&id)?;
        Ok(Some(account))
    } else {
        Ok(None)
    }
}

/// 更新账号配额（加索引写锁防与切号并发丢更新）
pub fn update_account_quota(account_id: &str, quota: QuotaData) -> Result<(), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut account = load_account(account_id)?;

    // 容错：如果新获取的 models 为空但之前有同项目数据，保留原有 models 仅更新元信息
    if quota.models.is_empty() {
        if let Some(ref existing_quota) = account.quota {
            if !existing_quota.models.is_empty()
                && existing_quota.project_id == quota.project_id
                && existing_quota.subscription_tier == quota.subscription_tier
            {
                modules::logger::log_warn(&format!(
                    "⚠️ 新配额 models 为空，保留原有 {} 个模型数据",
                    existing_quota.models.len()
                ));
                let mut merged_quota = existing_quota.clone();
                merged_quota.subscription_tier = quota.subscription_tier.clone();
                merged_quota.last_updated = quota.last_updated;
                if quota.has_paid_pro_lock.is_some() {
                    merged_quota.has_paid_pro_lock = quota.has_paid_pro_lock;
                }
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

/// 更新指定账号的三端本地黑盒登录态快照（切出热号、原生登录与本机导入时落盘，零云端请求）
pub fn update_account_auth_snapshot(
    account_id: &str,
    snapshot: crate::models::ClientAuthSnapshot,
) -> Result<(), String> {
    let _lock = ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|e| format!("获取锁失败: {}", e))?;
    let mut account = load_account(account_id)?;
    account.auth_snapshot = Some(snapshot);
    save_account(&account)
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
    if let Some(summary) = index.accounts.iter_mut().find(|item| item.id == account.id) {
        summary.last_used = account.last_used;
    }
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

/// 准备账号切换：纯本地校验账号启用态与本地快照/凭据完整性（零外部云端请求，Token 续期交由官方客户端自行完成）
pub async fn prepare_account_for_injection(account_id: &str) -> Result<Account, String> {
    let account_id = account_id.to_owned();
    let account = tokio::task::spawn_blocking(move || load_account(&account_id))
        .await
        .map_err(|error| error.to_string())??;
    if !account.enabled {
        return Err(format!(
            "账号 {} 当前未启用，请先在 AgyKit 主面板开启启用圆点后再切换",
            account.email
        ));
    }
    let has_snapshot = account
        .auth_snapshot
        .as_ref()
        .is_some_and(|s| s.has_desktop_credentials());
    let has_legacy_token = !account.token.refresh_token.trim().is_empty();
    if !has_snapshot && !has_legacy_token {
        return Err(format!(
            "账号 {} 缺少本地登录状态快照，请通过官方客户端重新登录",
            account.email
        ));
    }
    Ok(account)
}

/// 供 Telegram 远程切号指令（`/account <序号|关键词>`）使用的账号匹配结果
#[derive(Debug)]
pub enum AccountLookupResult<'a> {
    Matched(&'a Account),
    NoAccounts,
    OutOfRange { index: usize, total: usize },
    NotFound(String),
    Ambiguous(String, Vec<(usize, &'a Account)>),
}

pub fn lookup_account_by_arg<'a>(
    accounts: &'a [Account],
    raw_arg: &str,
) -> AccountLookupResult<'a> {
    if accounts.is_empty() {
        return AccountLookupResult::NoAccounts;
    }
    let arg = raw_arg.trim();
    if let Ok(num) = arg.parse::<usize>() {
        if num >= 1 && num <= accounts.len() {
            return AccountLookupResult::Matched(&accounts[num - 1]);
        }
        return AccountLookupResult::OutOfRange {
            index: num,
            total: accounts.len(),
        };
    }

    let needle = arg.to_ascii_lowercase();
    let exact: Vec<(usize, &Account)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            let email_lower = a.email.to_ascii_lowercase();
            let prefix = email_lower.split('@').next().unwrap_or("");
            let note_lower = a
                .notes
                .as_deref()
                .map(|n| n.trim().to_ascii_lowercase())
                .unwrap_or_default();
            email_lower == needle
                || prefix == needle
                || (!note_lower.is_empty() && note_lower == needle)
        })
        .collect();
    if exact.len() == 1 {
        return AccountLookupResult::Matched(exact[0].1);
    }
    if exact.len() > 1 {
        return AccountLookupResult::Ambiguous(arg.to_string(), exact);
    }

    let fuzzy: Vec<(usize, &Account)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            let email_lower = a.email.to_ascii_lowercase();
            let note_lower = a
                .notes
                .as_deref()
                .map(|n| n.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let id_lower = a.id.to_ascii_lowercase();
            email_lower.contains(&needle)
                || (!note_lower.is_empty() && note_lower.contains(&needle))
                || id_lower.starts_with(&needle)
        })
        .collect();
    match fuzzy.len() {
        0 => AccountLookupResult::NotFound(arg.to_string()),
        1 => AccountLookupResult::Matched(fuzzy[0].1),
        _ => AccountLookupResult::Ambiguous(arg.to_string(), fuzzy),
    }
}

/// 幂等静默清理历史版本遗留的本地 `/acc` Hook 配置（`~/.gemini/config/hooks.json` 中的 `agykit-account` 项、
/// `agykit-hook.cmd` 及历史 `SKILL.md`），防止升级后客户端调用已移除的本地 Hook 脚本。
pub fn cleanup_legacy_local_account_hook_files() {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let config_dir = home.join(".gemini").join("config");

    for legacy_name in ["account", "acc"] {
        let skill_dir = config_dir.join("skills").join(legacy_name);
        let skill_path = skill_dir.join("SKILL.md");
        if skill_path.exists() {
            let _ = modules::atomic_write::remove_file_locked(&skill_path);
            let _ = fs::remove_file(skill_dir.join("SKILL.md.bak"));
            let _ = fs::remove_dir(&skill_dir);
        }
    }

    let wrapper_path = config_dir.join("agykit-hook.cmd");
    if wrapper_path.exists() {
        let _ = modules::atomic_write::remove_file_locked(&wrapper_path);
    }

    let hooks_path = config_dir.join("hooks.json");
    let Ok(raw) = fs::read_to_string(&hooks_path) else {
        return;
    };
    let Ok(serde_json::Value::Object(mut root_map)) = serde_json::from_str::<serde_json::Value>(&raw)
    else {
        return;
    };
    if root_map.remove("agykit-account").is_some() {
        if let Ok(formatted) = serde_json::to_string_pretty(&serde_json::Value::Object(root_map)) {
            if modules::atomic_write::write_string_atomic_no_backup(&hooks_path, &formatted).is_ok()
            {
                modules::logger::log_info(
                    "[HookCleanup] 已自动清理历史本地 /acc Hook 配置（hooks.json 与 agykit-hook.cmd）",
                );
            }
        }
    }
}


