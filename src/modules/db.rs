use crate::{models::Account, utils::protobuf};
use base64::{engine::general_purpose, Engine as _};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::path::Path;
use std::time::Duration;

const OAUTH_TOKEN_KEY: &str = "antigravityUnifiedStateSync.oauthToken";
const USER_STATUS_KEY: &str = "antigravityUnifiedStateSync.userStatus";
const ENTERPRISE_PREF_KEY: &str = "antigravityUnifiedStateSync.enterprisePreferences";
const ONBOARDING_KEY: &str = "antigravityOnboarding";
const APP_STORAGE_LAST_LOGIN_USER_KEY: &str = "agy.onboarding.lastLoginUsername";
const APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY: &str = "agy.onboarding.lastLoginIsGcpTos";

#[derive(Debug, Clone, Default)]
pub struct AppStorageOnboardingSnapshot {
    pub existed: bool,
    pub last_login_username: Option<serde_json::Value>,
    pub last_login_is_gcp_tos: Option<serde_json::Value>,
}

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

/// 仅更新引导校验键并保留其余键值；解析失败直接熔断不覆写原文件
pub fn sync_app_storage_onboarding_to_path(path: &Path, account: &Account) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let mut map = parse_app_storage_object(path)?;
    let user_val = account
        .auth_snapshot
        .as_ref()
        .and_then(|snap| snap.app_storage_last_login_user.clone())
        .unwrap_or_else(|| serde_json::Value::String(account.email.clone()));
    let gcp_val = account
        .auth_snapshot
        .as_ref()
        .and_then(|snap| snap.app_storage_last_login_gcp_tos.clone())
        .unwrap_or_else(|| {
            let gcp_tos_str = if resolve_account_is_gcp_tos(account).unwrap_or(false) {
                "true"
            } else {
                "false"
            };
            serde_json::Value::String(gcp_tos_str.to_string())
        });
    map.insert(APP_STORAGE_LAST_LOGIN_USER_KEY.to_string(), user_val);
    map.insert(APP_STORAGE_LAST_LOGIN_GCP_TOS_KEY.to_string(), gcp_val);
    let serialized = serde_json::to_string(&serde_json::Value::Object(map))
        .map_err(|e| format!("序列化 app_storage.json 失败: {}", e))?;
    crate::modules::atomic_write::write_string_atomic_no_backup(path, &serialized)
}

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

#[derive(Debug, Clone, Default)]
pub struct StateDbAuthSnapshot {
    pub oauth_token: Option<Vec<u8>>,
    pub user_status: Option<Vec<u8>>,
    pub enterprise_preferences: Option<Vec<u8>>,
}

impl StateDbAuthSnapshot {
    fn has_any(&self) -> bool {
        self.oauth_token.is_some()
            || self.user_status.is_some()
            || self.enterprise_preferences.is_some()
    }

    fn from_client_auth_snapshot(snap: &crate::models::ClientAuthSnapshot) -> Option<Self> {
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

pub fn extract_email_from_user_status_bytes(bytes: &[u8]) -> Option<String> {
    let topic = general_purpose::STANDARD.decode(bytes).ok()?;
    protobuf::extract_email_from_unified_user_status(&topic)
}

pub fn extract_local_identity_email(
    desktop: Option<&crate::modules::antigravity_credential::DesktopCredentialSnapshot>,
    db_snap: Option<&StateDbAuthSnapshot>,
    app_snap: Option<&AppStorageOnboardingSnapshot>,
) -> Option<String> {
    if let Some(email) =
        desktop.and_then(crate::modules::antigravity_credential::active_email_from_desktop_snapshot)
    {
        return Some(email);
    }
    let db_email = db_snap
        .and_then(|s| s.user_status.as_deref())
        .and_then(extract_email_from_user_status_bytes);
    if db_email.is_some() {
        return db_email;
    }
    app_snap
        .and_then(|s| s.last_login_username.as_ref())
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .map(str::to_owned)
}

pub fn extract_email_from_client_auth_snapshot(
    snap: &crate::models::ClientAuthSnapshot,
) -> Option<String> {
    if let Some(email) =
        crate::modules::antigravity_credential::active_email_from_client_snapshot(snap)
    {
        return Some(email);
    }
    let db_email = snap
        .state_db_user_status_b64
        .as_deref()
        .and_then(|b64| general_purpose::STANDARD.decode(b64.trim()).ok())
        .and_then(|bytes| extract_email_from_user_status_bytes(&bytes));
    if db_email.is_some() {
        return db_email;
    }
    snap.app_storage_last_login_user
        .as_ref()
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .map(str::to_owned)
}

/// 按当前激活桌面凭据槽 -> state.vscdb -> app_storage.json 顺序只读提取本机当前身份邮箱
pub fn read_current_local_identity_email() -> Option<String> {
    if let Some(email) = crate::modules::antigravity_credential::read_active_antigravity_email() {
        return Some(email);
    }
    if let Ok(path) = crate::modules::antigravity_paths::legacy_state_db_path() {
        if let Some(email) = read_state_db_user_email(&path) {
            return Some(email);
        }
    }
    if let Ok(path) = crate::modules::antigravity_paths::app_storage_json_path() {
        if let Some(email) = read_app_storage_last_login_email(&path) {
            return Some(email);
        }
    }
    None
}

/// 剥离快照中属于其他账号或非激活槽位的陈旧凭据、state.vscdb 与 app_storage.json 缓存，防跨号污染
pub fn sanitize_client_auth_snapshot_for_email(
    snap: &mut crate::models::ClientAuthSnapshot,
    expected_email: &str,
) {
    let expected = expected_email.trim();
    if expected.is_empty() {
        return;
    }
    let slot_has_mismatched_email = |items: [&Option<String>; 3]| -> bool {
        items
            .into_iter()
            .filter_map(|opt| opt.as_deref())
            .filter_map(
                crate::modules::antigravity_credential::extract_id_token_email_from_raw_secret,
            )
            .any(|e| !e.eq_ignore_ascii_case(expected))
    };
    if slot_has_mismatched_email([
        &snap.unified_credential_raw,
        &snap.unified_fallback_token_raw,
        &snap.unified_cli_token_raw,
    ]) {
        snap.unified_credential_raw = None;
        snap.unified_fallback_token_raw = None;
        snap.unified_cli_token_raw = None;
        snap.unified_session_flag = Some(false);
    }
    if slot_has_mismatched_email([
        &snap.system_credential_raw,
        &snap.fallback_token_raw,
        &snap.cli_token_raw,
    ]) {
        snap.system_credential_raw = None;
        snap.fallback_token_raw = None;
        snap.cli_token_raw = None;
    }
    if snap.is_unified_active() {
        snap.system_credential_raw = None;
        snap.fallback_token_raw = None;
        snap.cli_token_raw = None;
        snap.unified_session_flag = Some(true);
    } else {
        snap.unified_credential_raw = None;
        snap.unified_fallback_token_raw = None;
        snap.unified_cli_token_raw = None;
        snap.unified_session_flag = Some(false);
    }

    let db_mismatch = snap
        .state_db_user_status_b64
        .as_deref()
        .and_then(|b64| general_purpose::STANDARD.decode(b64.trim()).ok())
        .and_then(|bytes| extract_email_from_user_status_bytes(&bytes))
        .is_some_and(|e| !e.eq_ignore_ascii_case(expected));
    if db_mismatch {
        snap.state_db_oauth_token_b64 = None;
        snap.state_db_user_status_b64 = None;
        snap.state_db_enterprise_pref_b64 = None;
    }
    let app_mismatch = snap
        .app_storage_last_login_user
        .as_ref()
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .is_some_and(|e| !e.eq_ignore_ascii_case(expected));
    if app_mismatch {
        snap.app_storage_last_login_user = None;
        snap.app_storage_last_login_gcp_tos = None;
    }
}

pub fn build_client_auth_snapshot(
    desktop: &crate::modules::antigravity_credential::DesktopCredentialSnapshot,
    db_snap: Option<&StateDbAuthSnapshot>,
    app_snap: Option<&AppStorageOnboardingSnapshot>,
) -> crate::models::ClientAuthSnapshot {
    let encode_opt = |bytes: Option<&[u8]>| -> Option<String> {
        bytes
            .filter(|b| !b.is_empty())
            .map(|b| general_purpose::STANDARD.encode(b))
    };

    crate::models::ClientAuthSnapshot {
        system_credential_raw: desktop.system_secret.clone(),
        fallback_token_raw: desktop.fallback_content.clone(),
        cli_token_raw: desktop.cli_content.clone(),
        unified_credential_raw: desktop.unified_secret.clone(),
        unified_fallback_token_raw: desktop.unified_fallback_content.clone(),
        unified_cli_token_raw: desktop.unified_cli_content.clone(),
        unified_session_flag: Some(desktop.unified_flag_present),
        state_db_oauth_token_b64: encode_opt(db_snap.and_then(|s| s.oauth_token.as_deref())),
        state_db_user_status_b64: encode_opt(db_snap.and_then(|s| s.user_status.as_deref())),
        state_db_enterprise_pref_b64: encode_opt(
            db_snap.and_then(|s| s.enterprise_preferences.as_deref()),
        ),
        app_storage_last_login_user: app_snap.and_then(|s| s.last_login_username.clone()),
        app_storage_last_login_gcp_tos: app_snap.and_then(|s| s.last_login_is_gcp_tos.clone()),
        captured_at: chrono::Utc::now().timestamp(),
    }
}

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

    Ok(build_client_auth_snapshot(
        &desktop,
        Some(&db_snap),
        Some(&app_snap),
    ))
}

fn resolve_account_is_gcp_tos(account: &Account) -> Option<bool> {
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

/// 过滤无效占位值 "aicode-consumers"，优先取 token.project_id，其次 quota.project_id
fn resolve_account_project_id(account: &Account) -> Option<String> {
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

fn open_state_db_readonly(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("只读打开数据库失败: {}", e))?;
    let _ = conn.busy_timeout(Duration::from_millis(300));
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

pub fn capture_state_db_auth_snapshot(db_path: &Path) -> Result<StateDbAuthSnapshot, String> {
    if !db_path.is_file() {
        return Ok(StateDbAuthSnapshot::default());
    }
    let conn = open_state_db_readonly(db_path)?;
    Ok(StateDbAuthSnapshot {
        oauth_token: read_item_blob(&conn, OAUTH_TOKEN_KEY)?,
        user_status: read_item_blob(&conn, USER_STATUS_KEY)?,
        enterprise_preferences: read_item_blob(&conn, ENTERPRISE_PREF_KEY)?,
    })
}

/// 仅清理认证键，保留 antigravityOnboarding 以免官方客户端重走首次引导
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

pub fn restore_state_db_auth_snapshot(
    db_path: &Path,
    snapshot: &StateDbAuthSnapshot,
) -> Result<(), String> {
    restore_state_db_auth_snapshot_internal(db_path, snapshot, false)
}

pub fn read_state_db_user_email(db_path: &Path) -> Option<String> {
    if !db_path.is_file() {
        return None;
    }
    let conn = open_state_db_readonly(db_path).ok()?;
    let bytes = read_item_blob(&conn, USER_STATUS_KEY).ok()??;
    extract_email_from_user_status_bytes(&bytes)
}

/// 优先原样事务恢复 auth_snapshot 中的 state.vscdb 字节；纯 Unified 无库字节时清场防旧号残留；其余旧号回退构造注入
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
        if snap.is_unified_active() {
            restore_state_db_auth_snapshot_internal(
                db_path,
                &StateDbAuthSnapshot::default(),
                true,
            )?;
            crate::modules::logger::log_info(&format!(
                "[DB] 已清理纯 Unified 账号 state.vscdb 残留认证键: {}",
                account.email
            ));
            return Ok("已清理纯 Unified 账号 state.vscdb 残留认证键".to_string());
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

        inject_user_status(&conn, "first@example.com").unwrap();
        assert_eq!(
            read_user_status_email(&conn).as_deref(),
            Some("first@example.com")
        );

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

        let raw_bad = "{broken json";
        std::fs::write(&path, raw_bad).unwrap();
        assert!(sync_app_storage_onboarding_to_path(&path, &acc).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw_bad);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_extract_local_identity_email_prefers_active_desktop_slot_and_sanitizes_stale_db() {
        let stale_payload = protobuf::create_minimal_user_status_payload("stale@gmail.com");
        let stale_topic = protobuf::create_unified_topic_entry("userStatusSentinelKey", &stale_payload);
        let stale_b64_bytes = general_purpose::STANDARD.encode(&stale_topic).into_bytes();

        let desktop = crate::modules::antigravity_credential::DesktopCredentialSnapshot {
            system_secret: Some(
                r#"{"token":{"refresh_token":"1//stale_leg"},"id_token_email":"stale@gmail.com"}"#
                    .to_string(),
            ),
            fallback_content: Some(r#"{"token":{"refresh_token":"1//stale_leg_no_email"}}"#.to_string()),
            unified_secret: Some(
                r#"{"token":{"refresh_token":"1//uni"},"unified":true,"id_token_email":"fresh@gmail.com"}"#
                    .to_string(),
            ),
            unified_flag_present: true,
            ..Default::default()
        };
        let db_snap = StateDbAuthSnapshot {
            oauth_token: Some(b"stale_oauth".to_vec()),
            user_status: Some(stale_b64_bytes),
            enterprise_preferences: Some(b"stale_pref".to_vec()),
        };
        let app_snap = AppStorageOnboardingSnapshot {
            existed: true,
            last_login_username: Some(serde_json::Value::String("stale@gmail.com".to_string())),
            last_login_is_gcp_tos: Some(serde_json::Value::String("false".to_string())),
        };

        assert_eq!(
            extract_local_identity_email(Some(&desktop), Some(&db_snap), Some(&app_snap)).as_deref(),
            Some("fresh@gmail.com")
        );

        let mut built = build_client_auth_snapshot(&desktop, Some(&db_snap), Some(&app_snap));
        assert_eq!(built.unified_session_flag, Some(true));
        assert_eq!(
            extract_email_from_client_auth_snapshot(&built).as_deref(),
            Some("fresh@gmail.com")
        );

        sanitize_client_auth_snapshot_for_email(&mut built, "fresh@gmail.com");
        assert!(built.state_db_oauth_token_b64.is_none());
        assert!(built.state_db_user_status_b64.is_none());
        assert!(built.state_db_enterprise_pref_b64.is_none());
        assert!(built.app_storage_last_login_user.is_none());
        assert!(built.app_storage_last_login_gcp_tos.is_none());
        assert!(built.system_credential_raw.is_none());
        assert!(built.fallback_token_raw.is_none());
        assert!(built.cli_token_raw.is_none());
        assert!(built.unified_credential_raw.is_some());
        assert_eq!(built.unified_session_flag, Some(true));
    }

    #[test]
    fn test_pure_unified_account_without_db_snapshot_clears_previous_state_db_keys() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("agykit_pure_uni_{}.vscdb", unique));
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value TEXT);")
                .unwrap();
        }
        // 先写入上一 Legacy 账号的 state.vscdb 认证键
        let prev_acc = make_test_account(Some(false), None);
        inject_account_token_to_path(&db_path, &prev_acc).unwrap();
        assert_eq!(
            read_state_db_user_email(&db_path).as_deref(),
            Some("test@example.com")
        );

        // 切入无 state_db_* 字节的纯 Unified 新账号：应清空旧 state.vscdb 认证键且保留 antigravityOnboarding=true
        let mut uni_acc = Account::new(
            "id-uni".to_string(),
            "uni@example.com".to_string(),
            TokenData::new(
                String::new(),
                "1//unified_only_rt".to_string(),
                0,
                Some("uni@example.com".to_string()),
                None,
            ),
        );
        uni_acc.auth_snapshot = Some(crate::models::ClientAuthSnapshot {
            unified_credential_raw: Some(
                r#"{"token":{"refresh_token":"1//unified_only_rt"},"unified":true,"id_token_email":"uni@example.com"}"#
                    .to_string(),
            ),
            unified_session_flag: Some(true),
            ..Default::default()
        });
        inject_account_token_to_path(&db_path, &uni_acc).unwrap();
        let after = capture_state_db_auth_snapshot(&db_path).unwrap();
        assert!(after.oauth_token.is_none());
        assert!(after.user_status.is_none());
        assert!(after.enterprise_preferences.is_none());
        let conn = open_state_db_readonly(&db_path).unwrap();
        let onboarding: Option<String> = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = ?",
                [ONBOARDING_KEY],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(onboarding.as_deref(), Some("true"));
        let _ = std::fs::remove_file(&db_path);
    }
}
