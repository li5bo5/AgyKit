//! 账号导入与备份恢复模块（纯本地零 Google 云端请求版）
//!
//! - 本机导入：读取官方客户端三端本地状态快照 + 2B 本地面板 / `state.vscdb` / `app_storage.json` 邮箱（0 Google 云端请求）；
//! - 备份恢复（设置页「恢复备份」）：解析 AgyKit 导出的完整 JSON 备份（兼容历史旧格式），先检测同邮箱冲突并由用户决定「保留本地跳过」或「覆盖已存在」，保留本机其他账号。

use crate::models::{self, Account};
use crate::modules;
use serde_json::Value;
use std::collections::HashSet;

/// 备份文件解析与同邮箱冲突预览结果
#[derive(Debug, Clone)]
pub struct BackupRestorePreview {
    pub accounts: Vec<Account>,
    pub duplicate_emails: Vec<String>,
}

/// 备份恢复执行结果统计
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRestoreResult {
    pub added: usize,
    pub overwritten: usize,
    pub skipped: usize,
}

/// 从本机已登录的官方 Antigravity 客户端纯本地导入当前账号（0 Google 云端请求）
pub async fn import_from_local_logic() -> Result<Account, String> {
    modules::logger::log_info("开始从本机官方 Antigravity 客户端纯本地读取登录状态...");

    let (system_cred, full_snapshot, db_email, app_email) = tokio::task::spawn_blocking(|| {
        let cred = modules::antigravity_credential::read_antigravity_system_credential()?;
        let snap = modules::db::capture_full_client_auth_snapshot()?;
        let db_email = modules::antigravity_paths::legacy_state_db_path()
            .ok()
            .and_then(|p| modules::db::read_state_db_user_email(&p));
        let app_email = modules::antigravity_paths::app_storage_json_path()
            .ok()
            .and_then(|p| modules::db::read_app_storage_last_login_email(&p));
        Ok::<_, String>((cred, snap, db_email, app_email))
    })
    .await
    .map_err(|e| format!("读取本机登录状态任务失败: {}", e))??;

    if !full_snapshot.has_desktop_credentials() && system_cred.is_none() {
        return Err("未找到官方 Antigravity 客户端登录状态，请先在官方客户端完成登录".to_string());
    }

    // 优先通过 2B 本机直连读取实时邮箱、显示名与初始额度（零云端请求）
    let live = modules::antigravity_capsule::probe_local_live_account_snapshot().await;
    let email = live
        .as_ref()
        .and_then(|l| l.email.as_deref())
        .map(str::trim)
        .filter(|v| v.contains('@'))
        .map(str::to_owned)
        .or_else(|| db_email.filter(|v| v.contains('@')))
        .or_else(|| app_email.filter(|v| v.contains('@')))
        .ok_or_else(|| {
            "已检测到登录凭据，但未能从本地客户端状态读取到邮箱，请先打开官方 Antigravity 客户端后重试"
                .to_string()
        })?;

    let display_name = live.as_ref().and_then(|l| l.display_name.clone());
    let initial_quota = live.as_ref().and_then(|l| l.quota.clone());
    let refresh_token = system_cred
        .map(|c| c.refresh_token)
        .unwrap_or_default();
    let project_id = initial_quota.as_ref().and_then(|q| q.project_id.clone());

    let token = models::TokenData::new(
        String::new(),
        refresh_token,
        0,
        Some(email.clone()),
        project_id,
        None,
    );

    let saved = tokio::task::spawn_blocking(move || -> Result<Account, String> {
        let mut account = modules::account::upsert_account_full(
            email,
            display_name,
            token,
            initial_quota,
            None,
            None,
            true,
        )?;
        modules::account::update_account_auth_snapshot(&account.id, full_snapshot.clone())?;
        account.auth_snapshot = Some(full_snapshot);
        Ok(account)
    })
    .await
    .map_err(|e| format!("保存本机导入账号失败: {}", e))??;

    modules::logger::log_info(&format!(
        "本机账号纯本地快照导入成功: {}",
        saved.email
    ));
    Ok(saved)
}

/// 解析 AgyKit 备份 JSON（支持完整 `Account` 数组或单对象，向下兼容含旧字段的历史备份）
pub fn parse_backup_accounts_json(raw: &str) -> Result<Vec<Account>, String> {
    let trimmed = raw.trim().strip_prefix('\u{feff}').unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return Err("备份文件内容为空".to_string());
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("备份文件不是有效的 JSON 格式: {}", e))?;

    let items: Vec<Value> = match val {
        Value::Array(arr) => arr,
        Value::Object(ref map) => {
            if let Some(Value::Array(arr)) = map.get("accounts") {
                arr.clone()
            } else {
                vec![val]
            }
        }
        _ => return Err("备份文件 JSON 根节点必须为账号数组或对象".to_string()),
    };

    let mut accounts = Vec::new();
    let mut seen_emails = HashSet::new();
    for item in items {
        let Ok(acc) = serde_json::from_value::<Account>(item) else {
            continue;
        };
        let email = acc.email.trim().to_string();
        if !email.contains('@') {
            continue;
        }
        let has_snapshot = acc
            .auth_snapshot
            .as_ref()
            .is_some_and(|s| s.has_desktop_credentials());
        let has_legacy_token = !acc.token.refresh_token.trim().is_empty();
        if !has_snapshot && !has_legacy_token {
            continue;
        }
        let key = email.to_ascii_lowercase();
        if seen_emails.insert(key) {
            accounts.push(acc);
        }
    }

    if accounts.is_empty() {
        return Err("备份文件中未找到可恢复的有效账号记录（需包含有效邮箱与本地登录快照或历史凭据）".to_string());
    }
    Ok(accounts)
}

/// 第一阶段：解析备份文件并与本机现有账号比对同邮箱冲突
pub fn preview_backup_json(raw: &str) -> Result<BackupRestorePreview, String> {
    let parsed = parse_backup_accounts_json(raw)?;
    let existing = modules::list_accounts().unwrap_or_default();
    let existing_emails: HashSet<String> = existing
        .iter()
        .map(|a| a.email.trim().to_ascii_lowercase())
        .collect();

    let duplicate_emails: Vec<String> = parsed
        .iter()
        .filter(|a| existing_emails.contains(&a.email.trim().to_ascii_lowercase()))
        .map(|a| a.email.trim().to_string())
        .collect();

    Ok(BackupRestorePreview {
        accounts: parsed,
        duplicate_emails,
    })
}

/// 第二阶段：执行备份恢复（保留本机已有其他账号；同邮箱按 `overwrite_existing` 决定跳过或覆盖）
pub fn apply_backup_restore(
    backup_accounts: Vec<Account>,
    overwrite_existing: bool,
) -> Result<BackupRestoreResult, String> {
    let existing = modules::list_accounts().unwrap_or_default();
    let existing_emails: HashSet<String> = existing
        .iter()
        .map(|a| a.email.trim().to_ascii_lowercase())
        .collect();

    let mut added = 0usize;
    let mut overwritten = 0usize;
    let mut skipped = 0usize;

    for acc in backup_accounts {
        let email_key = acc.email.trim().to_ascii_lowercase();
        let is_duplicate = existing_emails.contains(&email_key);
        if is_duplicate && !overwrite_existing {
            skipped += 1;
            continue;
        }

        let saved = modules::account::upsert_account_full(
            acc.email.clone(),
            acc.name.clone(),
            acc.token.clone(),
            acc.quota.clone(),
            acc.custom_label.clone(),
            acc.notes.clone(),
            false,
        )?;
        if let Some(snap) = acc.auth_snapshot.clone() {
            modules::account::update_account_auth_snapshot(&saved.id, snap)?;
        }
        if !acc.enabled {
            let _ = modules::account::set_account_enabled(&saved.id, false);
        }

        if is_duplicate {
            overwritten += 1;
        } else {
            added += 1;
        }
    }

    Ok(BackupRestoreResult {
        added,
        overwritten,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ClientAuthSnapshot, TokenData};

    #[test]
    fn parse_backup_supports_new_snapshot_and_legacy_token_accounts() {
        let mut new_acc = Account::new(
            "id_1".into(),
            "new@example.com".into(),
            TokenData::new(String::new(), String::new(), 0, Some("new@example.com".into()), None, None),
        );
        new_acc.auth_snapshot = Some(ClientAuthSnapshot {
            system_credential_raw: Some("{\"token\":{\"refresh_token\":\"rt1\"}}".into()),
            ..Default::default()
        });

        let legacy_acc = Account::new(
            "id_2".into(),
            "legacy@example.com".into(),
            TokenData::new("at".into(), "1//legacy_rt".into(), 3600, Some("legacy@example.com".into()), None, None),
        );

        let raw = serde_json::to_string(&vec![new_acc, legacy_acc]).unwrap();
        let parsed = parse_backup_accounts_json(&raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].email, "new@example.com");
        assert!(parsed[0].auth_snapshot.as_ref().unwrap().has_desktop_credentials());
        assert_eq!(parsed[1].email, "legacy@example.com");
        assert!(parsed[1].auth_snapshot.is_none());
    }

    #[test]
    fn parse_backup_rejects_empty_or_invalid_json() {
        assert!(parse_backup_accounts_json("").is_err());
        assert!(parse_backup_accounts_json("1//raw_refresh_token_only").is_err());
    }
}
