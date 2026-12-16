use crate::models::{self, Account};
use crate::modules;

/// 统一「本机导入」与「原生登录捕获」的收尾落库逻辑
pub(crate) async fn persist_captured_local_account(
    email: String,
    refresh_token: String,
    live: Option<modules::antigravity_capsule::LocalLiveAccountSnapshot>,
    auth_snapshot: Option<models::ClientAuthSnapshot>,
    err_label: &'static str,
) -> Result<Account, String> {
    let display_name = live.as_ref().and_then(|l| l.display_name.clone());
    let initial_quota = live.and_then(|l| l.quota);
    let project_id = initial_quota.as_ref().and_then(|q| q.project_id.clone());
    let token = models::TokenData::new(
        String::new(),
        refresh_token,
        0,
        Some(email.clone()),
        project_id,
    );

    tokio::task::spawn_blocking(move || {
        modules::account::upsert_account_full(
            email,
            display_name,
            token,
            initial_quota,
            auth_snapshot,
        )
    })
    .await
    .map_err(|e| format!("{}: {}", err_label, e))?
}

pub async fn import_from_local_logic() -> Result<Account, String> {
    modules::logger::log_info("开始从本机官方 Antigravity 客户端纯本地读取登录状态...");

    let full_snapshot =
        tokio::task::spawn_blocking(modules::db::capture_full_client_auth_snapshot)
            .await
            .map_err(|e| format!("读取本机登录状态任务失败: {}", e))??;

    if !full_snapshot.has_desktop_credentials() {
        return Err("未找到官方 Antigravity 客户端登录状态，请先在官方客户端完成登录".to_string());
    }

    let live = modules::antigravity_capsule::probe_local_live_account_snapshot().await;
    let email = live
        .as_ref()
        .and_then(|l| l.email.as_deref())
        .map(str::trim)
        .filter(|v| v.contains('@'))
        .map(str::to_owned)
        .or_else(|| modules::db::extract_email_from_client_auth_snapshot(&full_snapshot))
        .ok_or_else(|| {
            "已检测到登录凭据，但未能从本地客户端状态读取到邮箱，请先打开官方 Antigravity 客户端后重试"
                .to_string()
        })?;

    let refresh_token = full_snapshot
        .system_credential_raw
        .as_deref()
        .and_then(modules::antigravity_credential::extract_refresh_token_from_raw_secret)
        .or_else(|| {
            full_snapshot
                .fallback_token_raw
                .as_deref()
                .and_then(modules::antigravity_credential::extract_refresh_token_from_raw_secret)
        })
        .unwrap_or_default();

    let saved = persist_captured_local_account(
        email,
        refresh_token,
        live,
        Some(full_snapshot),
        "保存本机导入账号失败",
    )
    .await?;

    modules::logger::log_info(&format!(
        "本机账号纯本地快照导入成功: {}",
        saved.email
    ));
    Ok(saved)
}
