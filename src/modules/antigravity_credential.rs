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

const LEGACY_CRED_TARGET: &str = "gemini:antigravity";
const LEGACY_CRED_USER: &str = "antigravity";
const UNIFIED_CRED_TARGET: &str = "gemini:antigravity-unified";
const UNIFIED_CRED_USER: &str = "antigravity-unified";
const LEGACY_FALLBACK_FILE: &str = "jetski-standalone-oauth-token";
const UNIFIED_FALLBACK_FILE: &str = "jetski-standalone-oauth-token-unified";
const UNIFIED_SESSION_FLAG_FILE: &str = "antigravity-unified-session";
const CLI_DIR_NAME: &str = "antigravity-cli";
const LEGACY_CLI_TOKEN_FILE: &str = "antigravity-oauth-token";
const UNIFIED_CLI_TOKEN_FILE: &str = "antigravity-oauth-token-unified";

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

#[derive(Debug, serde::Deserialize)]
struct StoredCredentialEmailHint {
    #[serde(default)]
    id_token_email: Option<String>,
}

/// 仅提取当前业务所需的 refresh_token，系统凭据 JSON 中其余字段忽略
#[derive(Debug, Clone)]
pub struct AntigravitySystemCredential {
    pub refresh_token: String,
}

/// 桌面端双槽凭据快照（Legacy 槽 + Antigravity v2.41.3/v2.42.0+ Unified 槽与开关文件）
#[derive(Debug, Clone, Default)]
pub struct DesktopCredentialSnapshot {
    pub system_secret: Option<String>,
    pub fallback_path: Option<PathBuf>,
    pub fallback_content: Option<String>,
    pub cli_path: Option<PathBuf>,
    pub cli_content: Option<String>,
    pub unified_secret: Option<String>,
    pub unified_fallback_path: Option<PathBuf>,
    pub unified_fallback_content: Option<String>,
    pub unified_cli_path: Option<PathBuf>,
    pub unified_cli_content: Option<String>,
    pub unified_flag_path: Option<PathBuf>,
    pub unified_flag_present: bool,
}

struct DesktopCredentialPaths {
    legacy_fallback: PathBuf,
    legacy_cli: Option<PathBuf>,
    unified_fallback: PathBuf,
    unified_cli: Option<PathBuf>,
    unified_flag: PathBuf,
}

fn normalize_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn extract_refresh_token_from_raw_secret(secret: &str) -> Option<String> {
    parse_antigravity_system_credential(secret)
        .ok()
        .map(|c| c.refresh_token)
}

pub(crate) fn extract_id_token_email_from_raw_secret(secret: &str) -> Option<String> {
    let payload_json = secret.trim();
    if payload_json.is_empty() {
        return None;
    }
    let hint: StoredCredentialEmailHint = serde_json::from_str(payload_json).ok()?;
    hint.id_token_email
        .as_deref()
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .map(str::to_owned)
}

fn active_slot_pair<'a>(
    unified_active: bool,
    unified_sys: Option<&'a str>,
    unified_fb: Option<&'a str>,
    legacy_sys: Option<&'a str>,
    legacy_fb: Option<&'a str>,
) -> [Option<&'a str>; 2] {
    if unified_active {
        [unified_sys, unified_fb]
    } else {
        [legacy_sys, legacy_fb]
    }
}

pub(crate) fn active_refresh_token_from_client_snapshot(
    snap: &crate::models::ClientAuthSnapshot,
) -> Option<String> {
    active_slot_pair(
        snap.is_unified_active(),
        snap.unified_credential_raw.as_deref(),
        snap.unified_fallback_token_raw.as_deref(),
        snap.system_credential_raw.as_deref(),
        snap.fallback_token_raw.as_deref(),
    )
    .into_iter()
    .flatten()
    .find_map(extract_refresh_token_from_raw_secret)
}

pub(crate) fn active_email_from_client_snapshot(
    snap: &crate::models::ClientAuthSnapshot,
) -> Option<String> {
    active_slot_pair(
        snap.is_unified_active(),
        snap.unified_credential_raw.as_deref(),
        snap.unified_fallback_token_raw.as_deref(),
        snap.system_credential_raw.as_deref(),
        snap.fallback_token_raw.as_deref(),
    )
    .into_iter()
    .flatten()
    .find_map(extract_id_token_email_from_raw_secret)
}

pub(crate) fn active_email_from_desktop_snapshot(
    snap: &DesktopCredentialSnapshot,
) -> Option<String> {
    active_slot_pair(
        snap.unified_flag_present,
        snap.unified_secret.as_deref(),
        snap.unified_fallback_content.as_deref(),
        snap.system_secret.as_deref(),
        snap.fallback_content.as_deref(),
    )
    .into_iter()
    .flatten()
    .find_map(extract_id_token_email_from_raw_secret)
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

fn initialized_cli_session_paths(
    gemini_dir: &std::path::Path,
) -> Result<(Option<PathBuf>, Option<PathBuf>), String> {
    let directory = gemini_dir.join(CLI_DIR_NAME);
    match std::fs::metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => Ok((
            Some(directory.join(LEGACY_CLI_TOKEN_FILE)),
            Some(directory.join(UNIFIED_CLI_TOKEN_FILE)),
        )),
        Ok(_) => Ok((None, None)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((None, None)),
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

fn resolve_desktop_credential_paths() -> Result<DesktopCredentialPaths, String> {
    let home = crate::utils::home_dir().ok_or("无法获取 Home 目录")?;
    let gemini_dir = home.join(".gemini");
    let (legacy_cli, unified_cli) = initialized_cli_session_paths(&gemini_dir)?;
    Ok(DesktopCredentialPaths {
        legacy_fallback: gemini_dir.join(LEGACY_FALLBACK_FILE),
        legacy_cli,
        unified_fallback: gemini_dir.join(UNIFIED_FALLBACK_FILE),
        unified_cli,
        unified_flag: gemini_dir.join(UNIFIED_SESSION_FLAG_FILE),
    })
}

pub fn capture_desktop_credential_snapshot() -> Result<DesktopCredentialSnapshot, String> {
    let paths = resolve_desktop_credential_paths()?;

    let system_secret = read_system_credential_secret(LEGACY_CRED_TARGET)?;
    let fallback_content = read_optional_file(&paths.legacy_fallback)?;
    let cli_content = match paths.legacy_cli.as_deref() {
        Some(path) => read_optional_file(path)?,
        None => None,
    };

    let unified_secret = read_system_credential_secret(UNIFIED_CRED_TARGET)?;
    let unified_fallback_content = read_optional_file(&paths.unified_fallback)?;
    let unified_cli_content = match paths.unified_cli.as_deref() {
        Some(path) => read_optional_file(path)?,
        None => None,
    };
    let unified_flag_present = paths.unified_flag.is_file();

    Ok(DesktopCredentialSnapshot {
        system_secret,
        fallback_path: Some(paths.legacy_fallback),
        fallback_content,
        cli_path: paths.legacy_cli,
        cli_content,
        unified_secret,
        unified_fallback_path: Some(paths.unified_fallback),
        unified_fallback_content,
        unified_cli_path: paths.unified_cli,
        unified_cli_content,
        unified_flag_path: Some(paths.unified_flag),
        unified_flag_present,
    })
}

pub fn clear_antigravity_desktop_credentials() -> Result<(), String> {
    let paths = resolve_desktop_credential_paths()?;

    // 先删 Unified 开关，再清理新旧全部凭据槽与回退文件
    let _ = crate::modules::atomic_write::remove_file_locked(&paths.unified_flag)?;
    delete_system_payload(UNIFIED_CRED_TARGET)?;
    let _ = crate::modules::atomic_write::remove_file_locked(&paths.unified_fallback)?;
    if let Some(path) = paths.unified_cli.as_deref() {
        let _ = crate::modules::atomic_write::remove_file_locked(path)?;
    }

    delete_system_payload(LEGACY_CRED_TARGET)?;
    let _ = crate::modules::atomic_write::remove_file_locked(&paths.legacy_fallback)?;
    if let Some(path) = paths.legacy_cli.as_deref() {
        let _ = crate::modules::atomic_write::remove_file_locked(path)?;
    }
    Ok(())
}

fn sync_optional_secret_file(path: Option<&PathBuf>, content: Option<&str>) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    match content {
        Some(text) => crate::modules::atomic_write::write_secret_string_atomic(path, text),
        None => {
            let _ = crate::modules::atomic_write::remove_file_locked(path)?;
            Ok(())
        }
    }
}

pub fn restore_desktop_credential_snapshot(
    snapshot: &DesktopCredentialSnapshot,
) -> Result<(), String> {
    // 关闭 Unified 态时最先删除开关文件，防止中途失败留下“开关在但新槽已空/错号”的中间态
    if !snapshot.unified_flag_present {
        if let Some(ref flag_path) = snapshot.unified_flag_path {
            let _ = crate::modules::atomic_write::remove_file_locked(flag_path)?;
        }
    }

    match snapshot.system_secret.as_deref() {
        Some(secret) => write_system_payload(LEGACY_CRED_TARGET, LEGACY_CRED_USER, secret)?,
        None => delete_system_payload(LEGACY_CRED_TARGET)?,
    }
    sync_optional_secret_file(
        snapshot.fallback_path.as_ref(),
        snapshot.fallback_content.as_deref(),
    )?;
    sync_optional_secret_file(snapshot.cli_path.as_ref(), snapshot.cli_content.as_deref())?;

    match snapshot.unified_secret.as_deref() {
        Some(secret) => write_system_payload(UNIFIED_CRED_TARGET, UNIFIED_CRED_USER, secret)?,
        None => delete_system_payload(UNIFIED_CRED_TARGET)?,
    }
    sync_optional_secret_file(
        snapshot.unified_fallback_path.as_ref(),
        snapshot.unified_fallback_content.as_deref(),
    )?;
    sync_optional_secret_file(
        snapshot.unified_cli_path.as_ref(),
        snapshot.unified_cli_content.as_deref(),
    )?;

    // 启用 Unified 态时在全部凭据写入完成后最后原子创建 0 字节开关文件
    if snapshot.unified_flag_present {
        if let Some(ref flag_path) = snapshot.unified_flag_path {
            crate::modules::atomic_write::write_string_atomic_no_backup(flag_path, "")?;
        }
    }

    Ok(())
}

fn build_snapshot_desktop_target(
    snap: &crate::models::ClientAuthSnapshot,
    paths: DesktopCredentialPaths,
) -> DesktopCredentialSnapshot {
    let non_empty_opt = |opt: &Option<String>| -> Option<String> {
        opt.as_ref().filter(|s| !s.trim().is_empty()).cloned()
    };

    let unified_flag_present = snap.is_unified_active();

    // 1. Legacy 槽位：严禁与 Unified 槽位跨槽混拷；Unified 激活时同步清空磁盘残留 Legacy 槽，对齐官方 2.42.0 原生行为
    let (system_secret, fallback_content, cli_content) = if unified_flag_present {
        (None, None, None)
    } else {
        let sys_raw = non_empty_opt(&snap.system_credential_raw);
        let fb_raw = non_empty_opt(&snap.fallback_token_raw);
        let cli_raw = non_empty_opt(&snap.cli_token_raw);

        // 系统凭据原本为空且桌面回退文件超出 2560 字节上限时，保持 system_secret 为 None 防切号溢出报错
        let s_secret = sys_raw.clone().or_else(|| {
            fb_raw
                .as_ref()
                .filter(|raw| raw.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE)
                .cloned()
        });
        let fb = fb_raw.clone().or_else(|| sys_raw.clone());
        let cli = paths
            .legacy_cli
            .as_ref()
            .and_then(|_| cli_raw.or(sys_raw).or(fb_raw));
        (s_secret, fb, cli)
    };

    // 2. Unified 槽位（Antigravity v2.41.3 / v2.42.0+）
    let (unified_secret, unified_fallback_content, unified_cli_content) = if unified_flag_present {
        let uni_sys_raw = non_empty_opt(&snap.unified_credential_raw);
        let uni_fb_raw = non_empty_opt(&snap.unified_fallback_token_raw);
        let uni_cli_raw = non_empty_opt(&snap.unified_cli_token_raw);
        let u_secret = uni_sys_raw.clone().or_else(|| {
            uni_fb_raw
                .as_ref()
                .filter(|raw| raw.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE)
                .cloned()
        });
        // Windows Keyring 正常时 2.42.0 仅写系统凭据不落明文回退文件；仅当原快照含回退文件或系统凭据缺失时才写回退文件
        let u_fb = if uni_fb_raw.is_some() {
            uni_fb_raw.clone()
        } else if u_secret.is_none() {
            uni_sys_raw.clone()
        } else {
            None
        };
        let u_cli = paths
            .unified_cli
            .as_ref()
            .and_then(|_| uni_cli_raw.or(uni_sys_raw).or(uni_fb_raw));
        (u_secret, u_fb, u_cli)
    } else {
        (None, None, None)
    };

    DesktopCredentialSnapshot {
        system_secret,
        fallback_path: Some(paths.legacy_fallback),
        fallback_content,
        cli_path: paths.legacy_cli,
        cli_content,
        unified_secret,
        unified_fallback_path: Some(paths.unified_fallback),
        unified_fallback_content,
        unified_cli_path: paths.unified_cli,
        unified_cli_content,
        unified_flag_path: Some(paths.unified_flag),
        unified_flag_present,
    }
}

/// 优先原样写回 auth_snapshot；缺失时兼容按 account.token 构造，任一步失败复用已有备份自动回滚旧凭据
pub fn write_antigravity_desktop_switch_credentials(
    account: &Account,
    previous_backup: Option<&DesktopCredentialSnapshot>,
) -> Result<(), String> {
    let paths = resolve_desktop_credential_paths()?;
    let target = match account
        .auth_snapshot
        .as_ref()
        .filter(|s| s.has_desktop_credentials())
    {
        Some(snap) => {
            let slot_kind = if snap.is_unified_active() {
                "Unified"
            } else {
                "Legacy"
            };
            crate::modules::logger::log_info(&format!(
                "[Antigravity 2.0] 原样恢复本地黑盒桌面凭据快照 (slot={}): {}",
                slot_kind, account.email
            ));
            build_snapshot_desktop_target(snap, paths)
        }
        None => {
            let payload_json = build_antigravity_credential_payload(account)?;
            crate::modules::logger::log_info(&format!(
                "[Antigravity 2.0] 写入兼容系统凭据 (slot=Legacy): {}",
                account.email
            ));
            let cli_content = paths.legacy_cli.as_ref().map(|_| payload_json.clone());
            DesktopCredentialSnapshot {
                system_secret: Some(payload_json.clone()),
                fallback_path: Some(paths.legacy_fallback),
                fallback_content: Some(payload_json),
                cli_path: paths.legacy_cli,
                cli_content,
                unified_secret: None,
                unified_fallback_path: Some(paths.unified_fallback),
                unified_fallback_content: None,
                unified_cli_path: paths.unified_cli,
                unified_cli_content: None,
                unified_flag_path: Some(paths.unified_flag),
                unified_flag_present: false,
            }
        }
    };

    let owned_previous;
    let previous = match previous_backup {
        Some(snap) => Some(snap),
        None => {
            owned_previous = capture_desktop_credential_snapshot().ok();
            owned_previous.as_ref()
        }
    };
    if let Err(err) = restore_desktop_credential_snapshot(&target) {
        if let Some(snapshot) = previous {
            if let Err(rb_err) = restore_desktop_credential_snapshot(snapshot) {
                crate::modules::logger::log_warn(&format!(
                    "[Antigravity 2.0] 写凭据失败后回滚快照也失败: {}",
                    rb_err
                ));
            } else {
                crate::modules::logger::log_info(
                    "[Antigravity 2.0] 写凭据失败，已自动回滚原热账号凭据",
                );
            }
        }
        return Err(err);
    }

    Ok(())
}

fn delete_system_payload(target_name: &str) -> Result<(), String> {
    let target_wide: Vec<u16> = OsStr::new(target_name)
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
                "删除 Windows Credential Manager 凭据 ({}) 失败: {}",
                target_name, error
            ));
        }
    }
    Ok(())
}

fn write_system_payload(target_name: &str, user_name: &str, payload_json: &str) -> Result<(), String> {
    let target_wide: Vec<u16> = OsStr::new(target_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let user_wide: Vec<u16> = OsStr::new(user_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let secret = payload_json.as_bytes();
    if secret.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE {
        return Err(format!(
            "系统凭据 ({}) 体积 ({} 字节) 超出 Windows Credential Manager {} 字节上限",
            target_name,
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
                "写入 Windows Credential Manager ({}) 失败: {}",
                target_name,
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn read_system_credential_secret(target_name: &str) -> Result<Option<String>, String> {
    let target_wide: Vec<u16> = OsStr::new(target_name)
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
                "读取 Windows Credential Manager 凭据 ({}) 失败: {}",
                target_name, error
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

/// 严格按本机开关文件只读当前激活槽位凭据（禁止跨槽回退），供原生登录轮询与切号健康检查共用
pub fn read_active_antigravity_credential() -> Result<Option<AntigravitySystemCredential>, String> {
    let paths = resolve_desktop_credential_paths()?;
    let (cred_target, fallback_path) = if paths.unified_flag.is_file() {
        (UNIFIED_CRED_TARGET, &paths.unified_fallback)
    } else {
        (LEGACY_CRED_TARGET, &paths.legacy_fallback)
    };
    if let Some(secret) = read_system_credential_secret(cred_target)? {
        if let Ok(cred) = parse_antigravity_system_credential(&secret) {
            return Ok(Some(cred));
        }
    }
    if let Some(secret) = read_optional_file(fallback_path)? {
        if let Ok(cred) = parse_antigravity_system_credential(&secret) {
            return Ok(Some(cred));
        }
    }
    Ok(None)
}

pub(crate) fn read_active_antigravity_email() -> Option<String> {
    let paths = resolve_desktop_credential_paths().ok()?;
    let (cred_target, fallback_path) = if paths.unified_flag.is_file() {
        (UNIFIED_CRED_TARGET, &paths.unified_fallback)
    } else {
        (LEGACY_CRED_TARGET, &paths.legacy_fallback)
    };
    read_system_credential_secret(cred_target)
        .ok()
        .flatten()
        .and_then(|s| extract_id_token_email_from_raw_secret(&s))
        .or_else(|| {
            read_optional_file(fallback_path)
                .ok()
                .flatten()
                .and_then(|s| extract_id_token_email_from_raw_secret(&s))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, TokenData};

    fn make_test_paths() -> DesktopCredentialPaths {
        DesktopCredentialPaths {
            legacy_fallback: PathBuf::from("fb_legacy"),
            legacy_cli: Some(PathBuf::from("cli_legacy")),
            unified_fallback: PathBuf::from("fb_unified"),
            unified_cli: Some(PathBuf::from("cli_unified")),
            unified_flag: PathBuf::from("flag_unified"),
        }
    }

    #[test]
    fn oversize_id_token_is_trimmed_to_fit_windows_credential_limit() {
        let mut token = TokenData::new(
            "access_123".to_string(),
            "1//refresh_456".to_string(),
            3600,
            Some("user@example.com".to_string()),
            None,
        );
        token.id_token = Some("x".repeat(3000));
        let acc = Account::new("id1".to_string(), "user@example.com".to_string(), token);
        let payload = build_antigravity_credential_payload(&acc).expect("should build trimmed payload");
        assert!(payload.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE);
        assert!(!payload.contains("id_token"));
    }

    #[test]
    fn oversize_fallback_only_snapshot_keeps_system_secret_none() {
        let snap = crate::models::ClientAuthSnapshot {
            system_credential_raw: None,
            fallback_token_raw: Some("y".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE + 200)),
            ..Default::default()
        };
        let target = build_snapshot_desktop_target(&snap, make_test_paths());
        assert!(target.system_secret.is_none());
        assert_eq!(
            target.fallback_content.as_ref().map(String::len),
            Some(CRED_MAX_CREDENTIAL_BLOB_SIZE + 200)
        );
        assert!(!target.unified_flag_present);
        assert!(target.unified_secret.is_none());
        assert!(target.unified_fallback_content.is_none());
        assert!(target.unified_cli_content.is_none());
    }

    #[test]
    fn pure_unified_v242_snapshot_sets_flag_and_isolates_slots() {
        let uni_json = r#"{"token":{"refresh_token":"1//uni_rt"},"auth_method":"consumer","unified":true,"id_token_email":"uni@gmail.com"}"#;
        let snap = crate::models::ClientAuthSnapshot {
            unified_credential_raw: Some(uni_json.to_string()),
            unified_session_flag: Some(true),
            ..Default::default()
        };
        assert!(snap.has_desktop_credentials());
        assert_eq!(
            active_refresh_token_from_client_snapshot(&snap).as_deref(),
            Some("1//uni_rt")
        );
        assert_eq!(
            active_email_from_client_snapshot(&snap).as_deref(),
            Some("uni@gmail.com")
        );

        let target = build_snapshot_desktop_target(&snap, make_test_paths());
        assert!(target.unified_flag_present);
        assert_eq!(target.unified_secret.as_deref(), Some(uni_json));
        // 正常 Keyring 态不额外落盘明文 Unified 回退文件，且绝不把 Unified 凭据跨槽写入 Legacy
        assert!(target.unified_fallback_content.is_none());
        assert_eq!(target.unified_cli_content.as_deref(), Some(uni_json));
        assert!(target.system_secret.is_none());
        assert!(target.fallback_content.is_none());
        assert!(target.cli_content.is_none());
    }

    #[test]
    fn legacy_snapshot_clears_unified_slot_and_orphan_flag_is_ignored() {
        let legacy_json = r#"{"token":{"refresh_token":"1//leg_rt"},"auth_method":"consumer","id_token_email":"leg@gmail.com"}"#;
        // 即使异常快照带 unified_session_flag=true 但缺少 Unified 凭据，也应关闭开关以防掉登录
        let snap = crate::models::ClientAuthSnapshot {
            system_credential_raw: Some(legacy_json.to_string()),
            unified_session_flag: Some(true),
            ..Default::default()
        };
        assert!(snap.has_desktop_credentials());
        let target = build_snapshot_desktop_target(&snap, make_test_paths());
        assert!(!target.unified_flag_present);
        assert!(target.unified_secret.is_none());
        assert!(target.unified_fallback_content.is_none());
        assert!(target.unified_cli_content.is_none());
        assert_eq!(target.system_secret.as_deref(), Some(legacy_json));
        assert_eq!(
            active_email_from_client_snapshot(&snap).as_deref(),
            Some("leg@gmail.com")
        );
    }

    #[test]
    fn dual_slot_snapshot_picks_active_slot_by_flag() {
        let leg = r#"{"token":{"refresh_token":"1//old_rt"},"id_token_email":"old@gmail.com"}"#;
        let uni = r#"{"token":{"refresh_token":"1//new_rt"},"unified":true,"id_token_email":"new@gmail.com"}"#;
        let snap_uni = DesktopCredentialSnapshot {
            system_secret: Some(leg.to_string()),
            unified_secret: Some(uni.to_string()),
            unified_flag_present: true,
            ..Default::default()
        };
        assert_eq!(
            active_email_from_desktop_snapshot(&snap_uni).as_deref(),
            Some("new@gmail.com")
        );

        let snap_leg = DesktopCredentialSnapshot {
            system_secret: Some(leg.to_string()),
            unified_secret: Some(uni.to_string()),
            unified_flag_present: false,
            ..Default::default()
        };
        assert_eq!(
            active_email_from_desktop_snapshot(&snap_leg).as_deref(),
            Some("old@gmail.com")
        );

        // 激活槽缺少 id_token_email 时严禁跨槽回退读取非激活槽异号邮箱
        let leg_no_email = r#"{"token":{"refresh_token":"1//old_rt"}}"#;
        let snap_no_cross_fallback = DesktopCredentialSnapshot {
            system_secret: Some(leg_no_email.to_string()),
            unified_secret: Some(uni.to_string()),
            unified_flag_present: false,
            ..Default::default()
        };
        assert_eq!(active_email_from_desktop_snapshot(&snap_no_cross_fallback), None);

        // Unified 快照即使残留历史 Legacy 字段，恢复到磁盘时也必须清空 Legacy 槽
        let polluted_uni = crate::models::ClientAuthSnapshot {
            system_credential_raw: Some(leg.to_string()),
            fallback_token_raw: Some(leg.to_string()),
            cli_token_raw: Some(leg.to_string()),
            unified_credential_raw: Some(uni.to_string()),
            unified_session_flag: Some(true),
            ..Default::default()
        };
        let target_clean = build_snapshot_desktop_target(&polluted_uni, make_test_paths());
        assert!(target_clean.unified_flag_present);
        assert_eq!(target_clean.unified_secret.as_deref(), Some(uni));
        assert!(target_clean.system_secret.is_none());
        assert!(target_clean.fallback_content.is_none());
        assert!(target_clean.cli_content.is_none());

        // 缺少开关（unified_session_flag=false）的孤儿 Unified 凭据不得视为有效桌面凭据
        let orphan_uni = crate::models::ClientAuthSnapshot {
            unified_credential_raw: Some(uni.to_string()),
            unified_session_flag: Some(false),
            ..Default::default()
        };
        assert!(!orphan_uni.is_unified_active());
        assert!(!orphan_uni.has_desktop_credentials());
    }
}
