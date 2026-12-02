use crate::models::Account;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

#[repr(C)]
struct FileTime {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

#[repr(C)]
struct CredentialW {
    flags: u32,
    cred_type: u32,
    target_name: *const u16,
    comment: *const u16,
    last_written: FileTime,
    credential_blob_size: u32,
    credential_blob: *const u8,
    persist: u32,
    attribute_count: u32,
    attributes: *const std::ffi::c_void,
    target_alias: *const u16,
    user_name: *const u16,
}

#[link(name = "advapi32")]
extern "system" {
    fn CredWriteW(credential: *const CredentialW, flags: u32) -> i32;
    fn CredReadW(
        target_name: *const u16,
        type_: u32,
        flags: u32,
        credential: *mut *mut CredentialW,
    ) -> i32;
    fn CredDeleteW(target_name: *const u16, type_: u32, flags: u32) -> i32;
    fn CredFree(buffer: *mut std::ffi::c_void);
}

const CRED_TYPE_GENERIC: u32 = 1;
const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
const ERROR_NOT_FOUND: i32 = 1168;
const CRED_MAX_CREDENTIAL_BLOB_SIZE: usize = 2560;

#[derive(serde::Serialize)]
struct AntigravityCredentialToken {
    access_token: String,
    token_type: String,
    refresh_token: String,
    expiry: String,
}

#[derive(serde::Serialize)]
struct AntigravityCredentialPayload {
    token: AntigravityCredentialToken,
    auth_method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct StoredAntigravityCredentialToken {
    refresh_token: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct StoredAntigravityCredentialPayload {
    token: StoredAntigravityCredentialToken,
}

/// 系统凭据中实际在用的部分（仅 refresh_token，其余字段由 serde 忽略）
#[derive(Debug, Clone)]
pub struct AntigravitySystemCredential {
    pub refresh_token: String,
}

/// 桌面端全套凭据快照（Windows Credential Manager + 桌面回退文件 + CLI 会话文件）
#[derive(Debug, Clone, Default)]
pub struct DesktopCredentialSnapshot {
    pub system_secret: Option<String>,
    pub fallback_path: Option<PathBuf>,
    pub fallback_content: Option<String>,
    pub cli_path: Option<PathBuf>,
    pub cli_content: Option<String>,
}

fn normalize_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_antigravity_system_credential(
    secret: &str,
) -> Result<AntigravitySystemCredential, String> {
    let payload_json = secret.trim();
    if payload_json.is_empty() {
        return Err("Antigravity 系统凭据为空".to_string());
    }
    let payload: StoredAntigravityCredentialPayload = serde_json::from_str(payload_json)
        .map_err(|e| format!("解析 Antigravity 系统凭据失败: {}", e))?;
    let refresh_token = normalize_non_empty(payload.token.refresh_token.as_deref())
        .ok_or_else(|| "Antigravity 系统凭据缺少 refresh_token".to_string())?;

    Ok(AntigravitySystemCredential { refresh_token })
}

fn build_antigravity_credential_payload_inner(
    account: &Account,
    include_id_token: bool,
) -> Result<String, String> {
    let expiry = chrono::DateTime::from_timestamp(account.token.expiry_timestamp, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);

    serde_json::to_string(&AntigravityCredentialPayload {
        token: AntigravityCredentialToken {
            access_token: account.token.access_token.clone(),
            token_type: "Bearer".to_string(),
            refresh_token: account.token.refresh_token.clone(),
            expiry,
        },
        auth_method: "consumer".to_string(),
        id_token: if include_id_token {
            account.token.id_token.clone()
        } else {
            None
        },
    })
    .map_err(|e| format!("序列化 Antigravity 系统凭据失败: {}", e))
}

fn build_antigravity_credential_payload(account: &Account) -> Result<String, String> {
    let payload = build_antigravity_credential_payload_inner(account, true)?;
    if payload.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE && account.token.id_token.is_some() {
        crate::modules::logger::log_warn(&format!(
            "[Antigravity 2.0] 兼容系统凭据体积 ({} 字节) 超出 {} 字节上限，自动省略可选 id_token 重试",
            payload.len(),
            CRED_MAX_CREDENTIAL_BLOB_SIZE
        ));
        return build_antigravity_credential_payload_inner(account, false);
    }
    Ok(payload)
}

fn initialized_cli_session_path(
    gemini_dir: &std::path::Path,
) -> Result<Option<PathBuf>, String> {
    let directory = gemini_dir.join("antigravity-cli");
    match std::fs::metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(directory.join("antigravity-oauth-token"))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", directory.display())),
    }
}

fn read_optional_file(path: &std::path::Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取凭据文件 {} 失败: {}", path.display(), error)),
    }
}

/// 捕获当前桌面端全套凭据快照（切号失败回滚 / 原生登录捕获取消还原）
pub fn capture_desktop_credential_snapshot() -> Result<DesktopCredentialSnapshot, String> {
    let home = dirs::home_dir().ok_or("无法获取 Home 目录")?;
    let gemini_dir = home.join(".gemini");
    let fallback_path = gemini_dir.join("jetski-standalone-oauth-token");
    let cli_path = initialized_cli_session_path(&gemini_dir)?;

    let system_secret = read_antigravity_system_credential_secret()?;
    let fallback_content = read_optional_file(&fallback_path)?;
    let cli_content = match cli_path.as_deref() {
        Some(path) => read_optional_file(path)?,
        None => None,
    };

    Ok(DesktopCredentialSnapshot {
        system_secret,
        fallback_path: Some(fallback_path),
        fallback_content,
        cli_path,
        cli_content,
    })
}

/// 清空桌面端登录凭据（用于原生客户端登录捕获前暂清登录态）
pub fn clear_antigravity_desktop_credentials() -> Result<(), String> {
    let home = dirs::home_dir().ok_or("无法获取 Home 目录")?;
    let gemini_dir = home.join(".gemini");
    let fallback_path = gemini_dir.join("jetski-standalone-oauth-token");
    let cli_path = initialized_cli_session_path(&gemini_dir)?;

    delete_antigravity_system_payload()?;
    let _ = crate::modules::atomic_write::remove_file_locked(&fallback_path)?;
    if let Some(path) = cli_path.as_deref() {
        let _ = crate::modules::atomic_write::remove_file_locked(path)?;
    }
    Ok(())
}

/// 还原此前备份的桌面端全套凭据快照
pub fn restore_desktop_credential_snapshot(
    snapshot: &DesktopCredentialSnapshot,
) -> Result<(), String> {
    match snapshot.system_secret.as_deref() {
        Some(secret) => write_antigravity_system_payload(secret)?,
        None => delete_antigravity_system_payload()?,
    }

    if let Some(ref fallback_path) = snapshot.fallback_path {
        match snapshot.fallback_content.as_deref() {
            Some(content) => {
                crate::modules::atomic_write::write_secret_string_atomic(fallback_path, content)?;
            }
            None => {
                let _ = crate::modules::atomic_write::remove_file_locked(fallback_path)?;
            }
        }
    }

    if let Some(ref cli_path) = snapshot.cli_path {
        match snapshot.cli_content.as_deref() {
            Some(content) => {
                crate::modules::atomic_write::write_secret_string_atomic(cli_path, content)?;
            }
            None => {
                let _ = crate::modules::atomic_write::remove_file_locked(cli_path)?;
            }
        }
    }

    Ok(())
}

/// 将账号的本地黑盒桌面凭据快照原样写入系统凭据、桌面回退与 CLI 会话（任一步失败自动回滚）；
/// 若历史旧账号尚未保存 `auth_snapshot`，平滑回退为根据 `account.token` 构造写入。
pub fn write_antigravity_desktop_switch_credentials(account: &Account) -> Result<(), String> {
    if let Some(ref snap) = account.auth_snapshot {
        if snap.has_desktop_credentials() {
            let home = dirs::home_dir().ok_or("无法获取 Home 目录")?;
            let gemini_dir = home.join(".gemini");
            let fallback_path = gemini_dir.join("jetski-standalone-oauth-token");
            let cli_session = initialized_cli_session_path(&gemini_dir)?;
            let previous = capture_desktop_credential_snapshot().ok();

            let target = DesktopCredentialSnapshot {
                system_secret: snap
                    .system_credential_raw
                    .clone()
                    .or_else(|| snap.fallback_token_raw.clone()),
                fallback_path: Some(fallback_path),
                fallback_content: snap
                    .fallback_token_raw
                    .clone()
                    .or_else(|| snap.system_credential_raw.clone()),
                cli_path: cli_session.clone(),
                cli_content: snap
                    .cli_token_raw
                    .clone()
                    .or_else(|| snap.system_credential_raw.clone())
                    .or_else(|| snap.fallback_token_raw.clone()),
            };

            crate::modules::logger::log_info(&format!(
                "[Antigravity 2.0] 原样恢复本地黑盒桌面凭据快照: {}",
                account.email
            ));
            if let Err(err) = restore_desktop_credential_snapshot(&target) {
                if let Some(prev) = previous.as_ref() {
                    let _ = restore_desktop_credential_snapshot(prev);
                }
                return Err(err);
            }
            return Ok(());
        }
    }

    let payload_json = build_antigravity_credential_payload(account)?;
    let home = dirs::home_dir().ok_or("无法获取 Home 目录")?;
    let gemini_dir = home.join(".gemini");
    let fallback_path = gemini_dir.join("jetski-standalone-oauth-token");
    let cli_session = initialized_cli_session_path(&gemini_dir)?;
    let previous = capture_desktop_credential_snapshot().ok();

    crate::modules::logger::log_info(&format!(
        "[Antigravity 2.0] 写入兼容系统凭据: {}",
        account.email
    ));

    let write_all = || -> Result<(), String> {
        write_antigravity_system_payload(&payload_json)?;
        crate::modules::atomic_write::write_secret_string_atomic(&fallback_path, &payload_json)
            .map_err(|error| {
                format!("系统凭据已写入，但同步 Antigravity 桌面回退凭据失败，请重试切号: {error}")
            })?;
        if let Some(path) = cli_session.as_deref() {
            crate::modules::atomic_write::write_secret_string_atomic(path, &payload_json)
                .map_err(|error| format!("ANTIGRAVITY_SWITCH_STATE_SAVE_FAILED: agy: {error}"))?;
        }
        Ok(())
    };

    if let Err(err) = write_all() {
        if let Some(snapshot) = previous.as_ref() {
            if let Err(rb_err) = restore_desktop_credential_snapshot(snapshot) {
                crate::modules::logger::log_warn(&format!(
                    "[Antigravity 2.0] 写凭据失败后回滚快照也失败: {}",
                    rb_err
                ));
            } else {
                crate::modules::logger::log_info("[Antigravity 2.0] 写凭据失败，已自动回滚原热账号凭据");
            }
        }
        return Err(err);
    }

    crate::modules::logger::log_info("[Antigravity 2.0] 系统凭据与桌面回退凭据写入完成");
    Ok(())
}

fn delete_antigravity_system_payload() -> Result<(), String> {
    let target_wide: Vec<u16> = OsStr::new("gemini:antigravity")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if CredDeleteW(target_wide.as_ptr(), CRED_TYPE_GENERIC, 0) == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOT_FOUND) {
                return Ok(());
            }
            return Err(format!(
                "删除 Windows Credential Manager 凭据失败: {}",
                error
            ));
        }
    }
    Ok(())
}

fn write_antigravity_system_payload(payload_json: &str) -> Result<(), String> {
    let target_wide: Vec<u16> = OsStr::new("gemini:antigravity")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let user_wide: Vec<u16> = OsStr::new("antigravity")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let secret = payload_json.as_bytes();
    if secret.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE {
        return Err(format!(
            "系统凭据体积 ({} 字节) 超出 Windows Credential Manager {} 字节上限",
            secret.len(),
            CRED_MAX_CREDENTIAL_BLOB_SIZE
        ));
    }

    let credential = CredentialW {
        flags: 0,
        cred_type: CRED_TYPE_GENERIC,
        target_name: target_wide.as_ptr(),
        comment: ptr::null(),
        last_written: FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        },
        credential_blob_size: secret.len() as u32,
        credential_blob: secret.as_ptr(),
        persist: CRED_PERSIST_LOCAL_MACHINE,
        attribute_count: 0,
        attributes: ptr::null(),
        target_alias: ptr::null(),
        user_name: user_wide.as_ptr(),
    };

    unsafe {
        if CredWriteW(&credential, 0) == 0 {
            return Err(format!(
                "写入 Windows Credential Manager 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn read_antigravity_system_credential_secret() -> Result<Option<String>, String> {
    let target_wide: Vec<u16> = OsStr::new("gemini:antigravity")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut credential_ptr: *mut CredentialW = ptr::null_mut();

    unsafe {
        if CredReadW(
            target_wide.as_ptr(),
            CRED_TYPE_GENERIC,
            0,
            &mut credential_ptr,
        ) == 0
        {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOT_FOUND) {
                return Ok(None);
            }
            return Err(format!(
                "读取 Windows Credential Manager Antigravity 凭据失败: {}",
                error
            ));
        }

        if credential_ptr.is_null() {
            return Ok(None);
        }

        let credential = &*credential_ptr;
        let secret = if credential.credential_blob.is_null() || credential.credential_blob_size == 0
        {
            String::new()
        } else {
            let bytes = std::slice::from_raw_parts(
                credential.credential_blob,
                credential.credential_blob_size as usize,
            );
            String::from_utf8_lossy(bytes).trim().to_string()
        };
        CredFree(credential_ptr.cast());

        if secret.is_empty() {
            Ok(None)
        } else {
            Ok(Some(secret))
        }
    }
}

pub fn read_antigravity_system_credential() -> Result<Option<AntigravitySystemCredential>, String> {
    let Some(secret) = read_antigravity_system_credential_secret()? else {
        return Ok(None);
    };
    parse_antigravity_system_credential(&secret).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, TokenData};

    #[test]
    fn oversize_id_token_is_trimmed_to_fit_windows_credential_limit() {
        let mut token = TokenData::new(
            "access_123".to_string(),
            "1//refresh_456".to_string(),
            3600,
            Some("user@example.com".to_string()),
            None,
            None,
        );
        token.id_token = Some("x".repeat(3000));
        let acc = Account::new("id1".to_string(), "user@example.com".to_string(), token);
        let payload = build_antigravity_credential_payload(&acc).expect("should build trimmed payload");
        assert!(payload.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE);
        assert!(!payload.contains("id_token"));
    }
}
