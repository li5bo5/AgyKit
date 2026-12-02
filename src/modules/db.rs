use crate::{models::Account, utils::protobuf};
use base64::{engine::general_purpose, Engine as _};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;
use std::time::Duration;

const OAUTH_TOKEN_KEY: &str = "antigravityUnifiedStateSync.oauthToken";
const USER_STATUS_KEY: &str = "antigravityUnifiedStateSync.userStatus";
const ENTERPRISE_PREF_KEY: &str = "antigravityUnifiedStateSync.enterprisePreferences";
const ONBOARDING_KEY: &str = "antigravityOnboarding";
const APP_STORAGE_LAST_LOGIN_USER_KEY: &str = "agy.onboarding.lastLoginUsername";
const APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY: &str = "agy.onboarding.lastLoginIsGcpTos";

/// `%APPDATA%\Antigravity\app_storage.json` 引导校验键快照（用于切号失败回滚与黑盒状态持久化）
#[derive(Debug, Clone, Default)]
pub struct AppStorageOnboardingSnapshot {
    pub existed: bool,
    pub last_login_username: Option<serde_json::Value>,
    pub last_login_is_gcp_tos: Option<serde_json::Value>,
}

/// 从 `app_storage.json` 读取最近登录邮箱（本地零网络兜底）
pub fn read_app_storage_last_login_email(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let map = parse_app_storage_object(path).ok()?;
    map.get(APP_STORAGE_LAST_LOGIN_USER_KEY)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .map(str::to_owned)
}

fn parse_app_storage_object(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 app_storage.json 失败: {}", e))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("解析 app_storage.json 失败，已熔断跳过: {}", e))?;
    match val {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err("app_storage.json 根节点不是 JSON 对象，已熔断跳过".to_string()),
    }
}

/// 捕获 `app_storage.json` 中引导态校验键值快照；文件不存在时返回空快照
pub fn capture_app_storage_onboarding_snapshot(
    path: &Path,
) -> Result<AppStorageOnboardingSnapshot, String> {
    if !path.is_file() {
        return Ok(AppStorageOnboardingSnapshot::default());
    }
    let map = parse_app_storage_object(path)?;
    Ok(AppStorageOnboardingSnapshot {
        existed: true,
        last_login_username: map.get(APP_STORAGE_LAST_LOGIN_USER_KEY).cloned(),
        last_login_is_gcp_tos: map.get(APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY).cloned(),
    })
}

/// 原位同步 `app_storage.json` 的最近登录用户引导校验键，保留其余全部键值；解析失败直接熔断不覆盖
pub fn sync_app_storage_onboarding_to_path(path: &Path, account: &Account) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let mut map = parse_app_storage_object(path)?;
    if let Some(ref snap) = account.auth_snapshot {
        if let Some(ref user_val) = snap.app_storage_last_login_user {
            map.insert(APP_STORAGE_LAST_LOGIN_USER_KEY.to_string(), user_val.clone());
        } else {
            map.insert(
                APP_STORAGE_LAST_LOGIN_USER_KEY.to_string(),
                serde_json::Value::String(account.email.clone()),
            );
        }
        if let Some(ref gcp_val) = snap.app_storage_last_login_gcp_tos {
            map.insert(
                APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY.to_string(),
                gcp_val.clone(),
            );
        } else {
            let gcp_tos_str = if resolve_account_is_gcp_tos(account).unwrap_or(false) {
                "true"
            } else {
                "false"
            };
            map.insert(
                APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY.to_string(),
                serde_json::Value::String(gcp_tos_str.to_string()),
            );
        }
    } else {
        map.insert(
            APP_STORAGE_LAST_LOGIN_USER_KEY.to_string(),
            serde_json::Value::String(account.email.clone()),
        );
        let gcp_tos_str = if resolve_account_is_gcp_tos(account).unwrap_or(false) {
            "true"
        } else {
            "false"
        };
        map.insert(
            APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY.to_string(),
            serde_json::Value::String(gcp_tos_str.to_string()),
        );
    }
    let serialized = serde_json::to_string(&serde_json::Value::Object(map))
        .map_err(|e| format!("序列化 app_storage.json 失败: {}", e))?;
    crate::modules::atomic_write::write_string_atomic_no_backup(path, &serialized)
}

/// 恢复 `app_storage.json` 中引导校验键的原值（保留期间其它字段无损）
pub fn restore_app_storage_onboarding_snapshot(
    path: &Path,
    snapshot: &AppStorageOnboardingSnapshot,
) -> Result<(), String> {
    if !snapshot.existed || !path.is_file() {
        return Ok(());
    }
    let mut map = parse_app_storage_object(path)?;
    match &snapshot.last_login_username {
        Some(v) => {
            map.insert(APP_STORAGE_LAST_LOGIN_USER_KEY.to_string(), v.clone());
        }
        None => {
            map.remove(APP_STORAGE_LAST_LOGIN_USER_KEY);
        }
    }
    match &snapshot.last_login_is_gcp_tos {
        Some(v) => {
            map.insert(APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY.to_string(), v.clone());
        }
        None => {
            map.remove(APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY);
        }
    }
    let serialized = serde_json::to_string(&serde_json::Value::Object(map))
        .map_err(|e| format!("序列化回滚 app_storage.json 失败: {}", e))?;
    crate::modules::atomic_write::write_string_atomic_no_backup(path, &serialized)
}

/// `state.vscdb` 认证相关键值快照（用于原生登录捕获取消、切号异常回滚与黑盒状态持久化）
#[derive(Debug, Clone, Default)]
pub struct StateDbAuthSnapshot {
    pub oauth_token: Option<Vec<u8>>,
    pub user_status: Option<Vec<u8>>,
    pub enterprise_preferences: Option<Vec<u8>>,
}

impl StateDbAuthSnapshot {
    pub fn has_any(&self) -> bool {
        self.oauth_token.is_some()
            || self.user_status.is_some()
            || self.enterprise_preferences.is_some()
    }

    pub fn from_client_auth_snapshot(snap: &crate::models::ClientAuthSnapshot) -> Option<Self> {
        let decode_opt = |b64: &Option<String>| -> Option<Vec<u8>> {
            b64.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| general_purpose::STANDARD.decode(s).ok())
        };
        let state = Self {
            oauth_token: decode_opt(&snap.state_db_oauth_token_b64),
            user_status: decode_opt(&snap.state_db_user_status_b64),
            enterprise_preferences: decode_opt(&snap.state_db_enterprise_pref_b64),
        };
        state.has_any().then_some(state)
    }
}

/// 捕获当前本机官方客户端三端完整黑盒登录态快照（系统凭据 + state.vscdb + app_storage.json）
pub fn capture_full_client_auth_snapshot() -> Result<crate::models::ClientAuthSnapshot, String> {
    let desktop = crate::modules::antigravity_credential::capture_desktop_credential_snapshot()?;
    let db_snap = match crate::modules::antigravity_paths::legacy_state_db_path() {
        Ok(p) => capture_state_db_auth_snapshot(&p)?,
        Err(_) => StateDbAuthSnapshot::default(),
    };
    let app_snap = match crate::modules::antigravity_paths::app_storage_json_path() {
        Ok(p) => capture_app_storage_onboarding_snapshot(&p)?,
        Err(_) => AppStorageOnboardingSnapshot::default(),
    };

    let encode_opt = |bytes: &Option<Vec<u8>>| -> Option<String> {
        bytes
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(|b| general_purpose::STANDARD.encode(b))
    };

    Ok(crate::models::ClientAuthSnapshot {
        system_credential_raw: desktop.system_secret,
        fallback_token_raw: desktop.fallback_content,
        cli_token_raw: desktop.cli_content,
        state_db_oauth_token_b64: encode_opt(&db_snap.oauth_token),
        state_db_user_status_b64: encode_opt(&db_snap.user_status),
        state_db_enterprise_pref_b64: encode_opt(&db_snap.enterprise_preferences),
        app_storage_last_login_user: app_snap.last_login_username,
        app_storage_last_login_gcp_tos: app_snap.last_login_is_gcp_tos,
        captured_at: chrono::Utc::now().timestamp(),
    })
}

/// 推导账号的 is_gcp_tos 属性（优先使用 token 中的显式字段，若缺失则通过配额层级返回的 is_gcp_tos 判定）
pub fn resolve_account_is_gcp_tos(account: &Account) -> Option<bool> {
    if let Some(is_gcp_tos) = account.token.is_gcp_tos {
        return Some(is_gcp_tos);
    }
    if let Some(ref quota) = account.quota {
        if let Some(is_gcp_tos) = quota.is_gcp_tos {
            return Some(is_gcp_tos);
        }
    }
    None
}

/// 推导账号的 project_id 属性（优先 token，其次 quota；无合法项目则返回 None，严格过滤无效的 aicode-consumers）
pub fn resolve_account_project_id(account: &Account) -> Option<String> {
    if let Some(ref project_id) = account.token.project_id {
        let trimmed = project_id.trim();
        if !trimmed.is_empty() && trimmed != "aicode-consumers" {
            return Some(trimmed.to_string());
        }
    }
    if let Some(ref quota) = account.quota {
        if let Some(ref project_id) = quota.project_id {
            let trimmed = project_id.trim();
            if !trimmed.is_empty() && trimmed != "aicode-consumers" {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

struct TokenInjectionPayload<'a> {
    access_token: &'a str,
    refresh_token: &'a str,
    expiry: i64,
    is_gcp_tos: Option<bool>,
    id_token: Option<&'a str>,
    email: Option<&'a str>,
    project_id: Option<&'a str>,
}

fn open_state_db(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(db_path).map_err(|e| format!("打开数据库失败: {}", e))?;
    let _ = conn.busy_timeout(Duration::from_secs(3));
    Ok(conn)
}

fn read_item_blob(conn: &Connection, key: &str) -> Result<Option<Vec<u8>>, String> {
    conn.query_row(
        "SELECT CAST(value AS BLOB) FROM ItemTable WHERE key = ?",
        [key],
        |row| row.get::<_, Option<Vec<u8>>>(0),
    )
    .optional()
    .map_err(|e| format!("读取数据库键 {} 失败: {}", key, e))
    .map(|opt| opt.flatten())
}

fn write_or_delete_item_blob(
    conn: &Connection,
    key: &str,
    value: Option<&[u8]>,
) -> Result<(), String> {
    match value {
        Some(bytes) => {
            if let Ok(text) = std::str::from_utf8(bytes) {
                conn.execute(
                    "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
                    [key, text],
                )
            } else {
                conn.execute(
                    "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
                    rusqlite::params![key, bytes],
                )
            }
            .map_err(|e| format!("还原数据库键 {} 失败: {}", key, e))?;
        }
        None => {
            conn.execute("DELETE FROM ItemTable WHERE key = ?", [key])
                .map_err(|e| format!("清理数据库键 {} 失败: {}", key, e))?;
        }
    }
    Ok(())
}

/// 捕获 `state.vscdb` 中当前账号的认证键值快照
pub fn capture_state_db_auth_snapshot(db_path: &Path) -> Result<StateDbAuthSnapshot, String> {
    if !db_path.is_file() {
        return Ok(StateDbAuthSnapshot::default());
    }
    let conn = open_state_db(db_path)?;
    Ok(StateDbAuthSnapshot {
        oauth_token: read_item_blob(&conn, OAUTH_TOKEN_KEY)?,
        user_status: read_item_blob(&conn, USER_STATUS_KEY)?,
        enterprise_preferences: read_item_blob(&conn, ENTERPRISE_PREF_KEY)?,
    })
}

/// 暂清 `state.vscdb` 认证态（保留 `antigravityOnboarding`，避免官方端重走首次引导）
pub fn clear_state_db_auth(db_path: &Path) -> Result<(), String> {
    if !db_path.is_file() {
        return Ok(());
    }
    let mut conn = open_state_db(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("开启清理认证态事务失败: {}", e))?;
    tx.execute("DELETE FROM ItemTable WHERE key = ?", [OAUTH_TOKEN_KEY])
        .map_err(|e| format!("清理 OAuth 键失败: {}", e))?;
    tx.execute("DELETE FROM ItemTable WHERE key = ?", [USER_STATUS_KEY])
        .map_err(|e| format!("清理 UserStatus 键失败: {}", e))?;
    tx.execute("DELETE FROM ItemTable WHERE key = ?", [ENTERPRISE_PREF_KEY])
        .map_err(|e| format!("清理 EnterprisePreferences 键失败: {}", e))?;
    tx.commit()
        .map_err(|e| format!("提交清理认证态事务失败: {}", e))?;
    Ok(())
}

fn restore_state_db_auth_snapshot_internal(
    db_path: &Path,
    snapshot: &StateDbAuthSnapshot,
    ensure_onboarding: bool,
) -> Result<(), String> {
    if !db_path.is_file() {
        return Ok(());
    }
    let mut conn = open_state_db(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("开启还原认证态事务失败: {}", e))?;
    write_or_delete_item_blob(&tx, OAUTH_TOKEN_KEY, snapshot.oauth_token.as_deref())?;
    write_or_delete_item_blob(&tx, USER_STATUS_KEY, snapshot.user_status.as_deref())?;
    write_or_delete_item_blob(
        &tx,
        ENTERPRISE_PREF_KEY,
        snapshot.enterprise_preferences.as_deref(),
    )?;
    if ensure_onboarding {
        tx.execute(
            "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
            [ONBOARDING_KEY, "true"],
        )
        .map_err(|e| format!("写入 Onboarding 标记失败: {}", e))?;
    }
    tx.commit()
        .map_err(|e| format!("提交还原认证态事务失败: {}", e))?;
    Ok(())
}

/// 将备份的 `state.vscdb` 认证键值快照事务写回
pub fn restore_state_db_auth_snapshot(
    db_path: &Path,
    snapshot: &StateDbAuthSnapshot,
) -> Result<(), String> {
    restore_state_db_auth_snapshot_internal(db_path, snapshot, false)
}

/// 从 `state.vscdb` 读取当前写入的 userStatus 邮箱（供切号健康检查核对）
pub fn read_state_db_user_email(db_path: &Path) -> Option<String> {
    if !db_path.is_file() {
        return None;
    }
    let conn = open_state_db(db_path).ok()?;
    let bytes = read_item_blob(&conn, USER_STATUS_KEY).ok()??;
    let topic = general_purpose::STANDARD.decode(bytes.as_slice()).ok()?;
    protobuf::extract_email_from_unified_user_status(&topic)
}

/// 按账号数据注入 Token 到指定数据库路径：若账号携带 `ClientAuthSnapshot` 原始 state.vscdb 字节，优先原样事务恢复。
pub fn inject_account_token_to_path(db_path: &Path, account: &Account) -> Result<String, String> {
    if let Some(ref snap) = account.auth_snapshot {
        if let Some(db_snap) = StateDbAuthSnapshot::from_client_auth_snapshot(snap) {
            restore_state_db_auth_snapshot_internal(db_path, &db_snap, true)?;
            crate::modules::logger::log_info(&format!(
                "[DB] 已原样事务还原 state.vscdb 黑盒认证快照: {}",
                account.email
            ));
            return Ok("已原样恢复 state.vscdb 登录态快照".to_string());
        }
    }

    let resolved_is_gcp_tos = resolve_account_is_gcp_tos(account);
    let resolved_project_id = resolve_account_project_id(account);
    inject_token_to_path_with_metadata(
        db_path,
        TokenInjectionPayload {
            access_token: &account.token.access_token,
            refresh_token: &account.token.refresh_token,
            expiry: account.token.expiry_timestamp,
            is_gcp_tos: resolved_is_gcp_tos,
            id_token: account.token.id_token.as_deref(),
            email: Some(account.email.as_str()),
            project_id: resolved_project_id.as_deref(),
        },
    )
}

fn inject_token_to_path_with_metadata(
    db_path: &Path,
    payload: TokenInjectionPayload<'_>,
) -> Result<String, String> {
    crate::modules::logger::log_info(&format!("注入 Token 到数据库: {:?}", db_path));

    let mut conn = open_state_db(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("开启注入事务失败: {}", e))?;

    inject_unified_oauth_token(
        &tx,
        payload.access_token,
        payload.refresh_token,
        payload.expiry,
        payload.is_gcp_tos,
        payload.id_token,
    )?;

    if let Some(email) = payload
        .email
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        inject_user_status(&tx, email)?;
    }

    if let Some(project_id) = payload
        .project_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        inject_enterprise_project_preference(&tx, project_id)?;
    } else {
        clear_enterprise_project_preference(&tx)?;
    }

    // 注入 Onboarding 标记
    tx.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
        [ONBOARDING_KEY, "true"],
    )
    .map_err(|e| format!("写入 Onboarding 标记失败: {}", e))?;

    tx.commit()
        .map_err(|e| format!("提交 Token 注入事务失败: {}", e))?;

    crate::modules::logger::log_info("Token 注入成功");
    Ok(format!("Token 注入成功！\n数据库: {:?}", db_path))
}

fn inject_unified_oauth_token(
    conn: &Connection,
    access_token: &str,
    refresh_token: &str,
    expiry: i64,
    is_gcp_tos: Option<bool>,
    id_token: Option<&str>,
) -> Result<(), String> {
    let current_topic = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?",
            [OAUTH_TOKEN_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("读取 Unified OAuth 数据失败: {}", e))?
        .map(|value| {
            general_purpose::STANDARD
                .decode(value)
                .map_err(|e| format!("Unified OAuth Base64 解码失败: {}", e))
        })
        .transpose()?
        .unwrap_or_default();
    let mut topic =
        protobuf::remove_unified_topic_entry(&current_topic, "oauthTokenInfoSentinelKey")?;
    topic = protobuf::remove_unified_topic_entry(&topic, "authStateWithContextSentinelKey")?;

    // 创建 OAuthTokenInfo（二进制）
    let oauth_info = protobuf::create_oauth_info_with_metadata(
        access_token,
        refresh_token,
        expiry,
        is_gcp_tos,
        id_token,
    );

    // Topic.data: repeated map entry, field 1 = entry
    topic.extend(protobuf::create_unified_topic_entry(
        "oauthTokenInfoSentinelKey",
        &oauth_info,
    ));
    let topic_b64 = general_purpose::STANDARD.encode(&topic);

    conn.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
        [OAUTH_TOKEN_KEY, &topic_b64],
    )
    .map_err(|e| format!("写入新格式失败: {}", e))?;

    Ok(())
}

fn inject_user_status(conn: &Connection, email: &str) -> Result<(), String> {
    // 仅当现有 userStatus 明确解析出同一账号邮箱时才保留缓存；损坏或属于其他账号时均按新账号重建
    let existing = read_item_blob(conn, USER_STATUS_KEY)?;

    if let Some(existing) = existing {
        let existing_email = general_purpose::STANDARD
            .decode(existing.as_slice())
            .ok()
            .and_then(|topic| protobuf::extract_email_from_unified_user_status(&topic));

        if existing_email
            .as_deref()
            .is_some_and(|previous| previous.eq_ignore_ascii_case(email))
        {
            crate::modules::logger::log_info(
                "antigravityUnifiedStateSync.userStatus 保留现有缓存，由 Language Server 动态同步",
            );
            return Ok(());
        }
        crate::modules::logger::log_info(
            "antigravityUnifiedStateSync.userStatus 缺失有效邮箱或属于上一个账号，按新账号重建",
        );
    }

    let payload = protobuf::create_minimal_user_status_payload(email);
    let topic = protobuf::create_unified_topic_entry("userStatusSentinelKey", &payload);
    let topic_b64 = general_purpose::STANDARD.encode(topic);
    conn.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
        [USER_STATUS_KEY, &topic_b64],
    )
    .map_err(|e| format!("写入 UserStatus 失败: {}", e))?;
    Ok(())
}

fn inject_enterprise_project_preference(conn: &Connection, project_id: &str) -> Result<(), String> {
    let payload = protobuf::create_string_value_payload(project_id);
    let topic = protobuf::create_unified_topic_entry("enterpriseGcpProjectId", &payload);
    let topic_b64 = general_purpose::STANDARD.encode(topic);
    conn.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
        [ENTERPRISE_PREF_KEY, &topic_b64],
    )
    .map_err(|e| format!("写入 Enterprise Preference 失败: {}", e))?;
    Ok(())
}

fn clear_enterprise_project_preference(conn: &Connection) -> Result<(), String> {
    conn.execute("DELETE FROM ItemTable WHERE key = ?", [ENTERPRISE_PREF_KEY])
        .map_err(|e| format!("清理 Enterprise Preference 失败: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, QuotaData, TokenData};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_test_account(is_gcp_tos: Option<bool>, quota: Option<QuotaData>) -> Account {
        let mut token = TokenData::new(
            "access".to_string(),
            "refresh".to_string(),
            3600,
            Some("test@example.com".to_string()),
            None,
            None,
        );
        token.is_gcp_tos = is_gcp_tos;
        let mut account = Account::new("id-1".to_string(), "test@example.com".to_string(), token);
        account.quota = quota;
        account
    }

    #[test]
    fn test_inject_user_status_replaces_state_from_previous_account_and_corrupted_value() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value BLOB);")
            .unwrap();

        inject_user_status(&conn, "first@example.com").unwrap();
        assert_eq!(
            read_user_status_email(&conn).as_deref(),
            Some("first@example.com")
        );

        // 同一账号重复注入：保留已缓存的完整配置
        inject_user_status(&conn, "first@example.com").unwrap();
        assert_eq!(
            read_user_status_email(&conn).as_deref(),
            Some("first@example.com")
        );

        // 损坏的 userStatus 不再被误保留，应按新账号重建
        conn.execute(
            "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)",
            [USER_STATUS_KEY, "not-valid-base64!!!"],
        )
        .unwrap();
        inject_user_status(&conn, "repaired@example.com").unwrap();
        assert_eq!(
            read_user_status_email(&conn).as_deref(),
            Some("repaired@example.com")
        );

        // BLOB 存储也能正确替换为新账号
        conn.execute_batch("UPDATE ItemTable SET value = CAST(value AS BLOB);")
            .unwrap();
        inject_user_status(&conn, "third@example.com").unwrap();
        assert_eq!(
            read_user_status_email(&conn).as_deref(),
            Some("third@example.com")
        );
    }

    #[test]
    fn test_state_db_auth_snapshot_clear_and_restore() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("agykit_db_test_{}.vscdb", unique));
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value TEXT);")
                .unwrap();
        }
        let acc = make_test_account(Some(false), None);
        inject_account_token_to_path(&db_path, &acc).unwrap();
        assert_eq!(
            read_state_db_user_email(&db_path).as_deref(),
            Some("test@example.com")
        );

        let snap = capture_state_db_auth_snapshot(&db_path).unwrap();
        clear_state_db_auth(&db_path).unwrap();
        assert!(read_state_db_user_email(&db_path).is_none());

        restore_state_db_auth_snapshot(&db_path, &snap).unwrap();
        assert_eq!(
            read_state_db_user_email(&db_path).as_deref(),
            Some("test@example.com")
        );
        let _ = std::fs::remove_file(&db_path);
    }

    fn read_user_status_email(conn: &Connection) -> Option<String> {
        let value: Vec<u8> = conn
            .query_row(
                "SELECT CAST(value AS BLOB) FROM ItemTable WHERE key = 'antigravityUnifiedStateSync.userStatus'",
                [],
                |row| row.get(0),
            )
            .ok()?;
        let topic = general_purpose::STANDARD.decode(value.as_slice()).ok()?;
        protobuf::extract_email_from_unified_user_status(&topic)
    }

    #[test]
    fn test_resolve_account_is_gcp_tos_from_token() {
        let acc_true = make_test_account(Some(true), None);
        assert_eq!(resolve_account_is_gcp_tos(&acc_true), Some(true));

        let acc_false = make_test_account(Some(false), None);
        assert_eq!(resolve_account_is_gcp_tos(&acc_false), Some(false));
    }

    #[test]
    fn test_resolve_account_is_gcp_tos_from_quota() {
        let mut quota = QuotaData::new();
        quota.is_gcp_tos = Some(true);
        let acc = make_test_account(None, Some(quota));
        assert_eq!(resolve_account_is_gcp_tos(&acc), Some(true));

        let mut quota_tier = QuotaData::new();
        quota_tier.tier_id = Some("standard-tier".to_string());
        let acc_tier = make_test_account(None, Some(quota_tier));
        assert_eq!(resolve_account_is_gcp_tos(&acc_tier), None);

        let mut quota_sub = QuotaData::new();
        quota_sub.subscription_tier = Some("standard-tier".to_string());
        let acc_sub = make_test_account(None, Some(quota_sub));
        assert_eq!(resolve_account_is_gcp_tos(&acc_sub), None);

        let mut quota_free = QuotaData::new();
        quota_free.tier_id = Some("free-tier".to_string());
        let acc_free = make_test_account(None, Some(quota_free));
        assert_eq!(resolve_account_is_gcp_tos(&acc_free), None);
    }

    #[test]
    fn test_resolve_account_project_id() {
        let mut acc_token = make_test_account(Some(true), None);
        acc_token.token.project_id = Some("custom-project".to_string());
        assert_eq!(
            resolve_account_project_id(&acc_token),
            Some("custom-project".to_string())
        );

        let mut quota = QuotaData::new();
        quota.project_id = Some("quota-project".to_string());
        let acc_quota = make_test_account(Some(false), Some(quota));
        assert_eq!(
            resolve_account_project_id(&acc_quota),
            Some("quota-project".to_string())
        );

        let mut acc_dirty = make_test_account(Some(true), None);
        acc_dirty.token.project_id = Some("aicode-consumers".to_string());
        assert_eq!(resolve_account_project_id(&acc_dirty), None);

        let acc_tos = make_test_account(Some(true), None);
        assert_eq!(resolve_account_project_id(&acc_tos), None);

        let acc_personal = make_test_account(Some(false), None);
        assert_eq!(resolve_account_project_id(&acc_personal), None);
    }

    #[test]
    fn test_app_storage_onboarding_sync_preserves_other_keys_restores_and_fuses_malformed() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("agykit_app_storage_{}.json", nanos));

        // 1. 正常 JSON：同步两键同时完整保留原有配置与扩展字段
        std::fs::write(
            &path,
            r#"{"agy.onboarding.lastLoginUsername":"old@example.com","agy.onboarding.lastLoginIsGcpTos":"true","keepNested":{"theme":"light","items":[1,2,3]}}"#,
        )
        .unwrap();

        let snap = capture_app_storage_onboarding_snapshot(&path).unwrap();
        let acc = make_test_account(Some(false), None);
        sync_app_storage_onboarding_to_path(&path, &acc).unwrap();

        let updated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            updated.get(APP_STORAGE_LAST_LOGIN_USER_KEY).and_then(|v| v.as_str()),
            Some("test@example.com")
        );
        assert_eq!(
            updated.get(APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY).and_then(|v| v.as_str()),
            Some("false")
        );
        assert_eq!(
            updated.pointer("/keepNested/theme").and_then(|v| v.as_str()),
            Some("light")
        );

        // 2. 回滚快照恢复原值
        restore_app_storage_onboarding_snapshot(&path, &snap).unwrap();
        let restored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            restored.get(APP_STORAGE_LAST_LOGIN_USER_KEY).and_then(|v| v.as_str()),
            Some("old@example.com")
        );
        assert_eq!(
            restored.get(APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY).and_then(|v| v.as_str()),
            Some("true")
        );

        // 3. 畸形 JSON 必须熔断不覆盖原文件
        let raw_bad = "{broken json";
        std::fs::write(&path, raw_bad).unwrap();
        assert!(sync_app_storage_onboarding_to_path(&path, &acc).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw_bad);

        let _ = std::fs::remove_file(&path);
    }
}
