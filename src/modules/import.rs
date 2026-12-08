//! 本机官方客户端账号导入模块（纯本地零 Google 云端请求版）
//!
//! 读取官方客户端三端本地状态快照 + 2B 本地面板 / `state.vscdb` / `app_storage.json` 邮箱（0 Google 云端请求）。

use crate::models::{self, Account};
use crate::modules;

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
            Some(true),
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
