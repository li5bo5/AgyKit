//! 账号导入模块（重写版）
//!
//! - 本机导入：读取 Windows Credential Manager (`gemini:antigravity`)，优先直接复用官方客户端本地同源面板获取邮箱与初始额度（零额外云端查询）；
//! - 文本/备份导入：支持完整 `Account` JSON 备份（完整保留原配额快照）、简化 JSON、2~5 段 `----` 分隔行、单/多行纯 `1//...` Refresh Token；
//! - 新导入且无初始配额的账号：在导入当下克制单点同步一次初始配额（串行、遇 429/401 熔断即停）。

use crate::models;
use crate::modules;
use serde_json::Value;

/// 从本机已登录的官方 Antigravity 客户端导入当前账号（优先零云端直读本地面板）
pub async fn import_from_local_logic() -> Result<models::Account, String> {
    modules::logger::log_info("开始从本机 Antigravity 客户端导入当前登录账号...");
    let system_credential = modules::antigravity_credential::read_antigravity_system_credential()?
        .ok_or_else(|| {
            "未找到 Antigravity 系统凭据，请先在官方 Antigravity 客户端中完成登录".to_string()
        })?;

    // 优先通过本地同源 CDP 面板获取当前账号的邮箱、显示名与初始额度（零云端请求）
    if let Some(live) = modules::antigravity_capsule::probe_local_live_account_snapshot().await {
        if let Some(email) = live
            .email
            .as_deref()
            .map(str::trim)
            .filter(|v| v.contains('@'))
        {
            let token = models::TokenData::new(
                String::new(),
                system_credential.refresh_token.clone(),
                0,
                Some(email.to_string()),
                live.quota.as_ref().and_then(|q| q.project_id.clone()),
                None,
            );
            let account = modules::account::upsert_account_full(
                email.to_string(),
                live.display_name,
                token,
                live.quota,
                None,
                None,
                true,
            )?;
            modules::logger::log_info(&format!(
                "本机账号零云端直读面板导入成功: {}",
                account.email
            ));
            return Ok(account);
        }
    }

    // 兜底：若客户端未运行或本地面板未就绪，则走单次 OAuth 换取邮箱并初始化一次配额
    let mut account =
        import_from_refresh_token(system_credential.refresh_token, "Antigravity 系统凭据", true)
            .await?;
    sync_initial_quota_if_missing(&mut account).await;
    Ok(account)
}

async fn import_from_refresh_token(
    refresh_token: String,
    source_label: &str,
    set_as_current: bool,
) -> Result<models::Account, String> {
    let refresh_token = refresh_token.trim().to_string();
    if refresh_token.is_empty() {
        return Err(format!("{} refresh_token 为空", source_label));
    }

    modules::logger::log_info(&format!(
        "从{}获取到 refresh_token (len={})",
        source_label,
        refresh_token.len()
    ));

    let token_response = modules::oauth::refresh_access_token(&refresh_token).await?;
    let user_info = modules::oauth::get_user_info(&token_response.access_token).await?;
    let email = user_info.email.clone();

    let token = models::TokenData::new(
        token_response.access_token,
        token_response
            .refresh_token
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(refresh_token),
        token_response.expires_in,
        Some(email.clone()),
        None,
        None,
    )
    .with_oauth_metadata(token_response.oauth_client_key, token_response.id_token);

    let account = modules::account::upsert_account_full(
        email.clone(),
        user_info.get_display_name(),
        token,
        None,
        None,
        None,
        set_as_current,
    )?;
    modules::logger::log_info(&format!("账号导入成功: {}", email));
    Ok(account)
}

/// 新添加/导入且无配额缓存的账号：克制执行一次单点初始配额同步（受全局串行锁与 429/401 熔断保护）
async fn sync_initial_quota_if_missing(account: &mut models::Account) {
    if account.quota.is_some() || account.pending_oauth || account.disabled {
        return;
    }
    if modules::quota::check_global_rate_limit_breaker().is_err() {
        return;
    }
    let Ok(_permit) = modules::quota::acquire_single_cold_refresh_permit().await else {
        return;
    };
    if modules::quota::check_global_rate_limit_breaker().is_err() {
        return;
    }
    match modules::fetch_quota_with_fresh_token(account, true).await {
        Ok(quota) => {
            if let Err(err) = modules::update_account_quota(&account.id, quota) {
                modules::logger::log_warn(&format!(
                    "[Import] 写入新账号初始配额失败 ({}): {}",
                    account.email, err
                ));
            } else if let Ok(reloaded) = modules::load_account(&account.id) {
                *account = reloaded;
            }
            modules::quota::mark_cold_account_refreshed(&account.id);
        }
        Err(err) => {
            modules::logger::log_warn(&format!(
                "[Import] 新账号初始配额初始化失败 ({}): {}",
                account.email, err
            ));
        }
    }
}

fn nonempty_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn looks_like_google_refresh_token(value: &str) -> bool {
    value.trim().starts_with("1//")
}

fn validate_delimited_email(email: &str) -> Result<(), String> {
    if email.is_empty() || !email.contains('@') {
        return Err("邮箱格式无效".to_string());
    }
    let (local, domain) = email
        .split_once('@')
        .ok_or_else(|| "邮箱格式无效".to_string())?;
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        return Err("邮箱格式无效".to_string());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DelimitedAccountLine {
    email: String,
    refresh_token: Option<String>,
}

/// 解析 2~5 段 `----` 分隔行（支持 `email----1//token`、`email----pwd----1//token`、`email----pwd----rec----1//token` 等）
fn parse_delimited_account_line(line: &str) -> Result<DelimitedAccountLine, String> {
    let parts: Vec<&str> = line.split("----").map(str::trim).collect();
    if parts.len() < 2 || parts.len() > 5 {
        return Err("分隔字段数量无效（需为 2~5 段）".to_string());
    }
    validate_delimited_email(parts[0])?;
    let email = parts[0].to_string();
    let refresh_token = parts
        .iter()
        .skip(1)
        .rev()
        .find(|part| looks_like_google_refresh_token(part))
        .and_then(|part| nonempty_value(part))
        .or_else(|| {
            if parts.len() == 5 {
                nonempty_value(parts[4])
            } else {
                None
            }
        });
    Ok(DelimitedAccountLine {
        email,
        refresh_token,
    })
}

async fn import_delimited_account_line(
    parsed: DelimitedAccountLine,
) -> Result<models::Account, String> {
    if let Some(refresh_token) = parsed
        .refresh_token
        .as_deref()
        .filter(|value| looks_like_google_refresh_token(value))
        .map(str::to_string)
    {
        match modules::oauth::refresh_access_token(&refresh_token).await {
            Ok(token_response) => {
                let token = models::TokenData::new(
                    token_response.access_token,
                    token_response
                        .refresh_token
                        .filter(|v| !v.trim().is_empty())
                        .unwrap_or_else(|| refresh_token.clone()),
                    token_response.expires_in,
                    Some(parsed.email.clone()),
                    None,
                    None,
                )
                .with_oauth_metadata(token_response.oauth_client_key, token_response.id_token);
                let mut acc = modules::upsert_account(parsed.email, None, token)?;
                sync_initial_quota_if_missing(&mut acc).await;
                return Ok(acc);
            }
            Err(error) => {
                modules::logger::log_error(&format!(
                    "刷新 Token 失败 {}，改为导入待登录账号: {}",
                    parsed.email, error
                ));
            }
        }
    }
    modules::account::create_pending_oauth_account(parsed.email, None)
}

#[derive(Debug, serde::Deserialize)]
struct SimpleAccount {
    #[serde(default)]
    email: Option<String>,
    #[serde(default, alias = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(default, alias = "pendingOAuth")]
    pending_oauth: bool,
    #[serde(default, alias = "authorizationStatus")]
    authorization_status: Option<String>,
    #[serde(default, alias = "customLabel")]
    custom_label: Option<String>,
    #[serde(
        default,
        alias = "account_note",
        alias = "accountNote",
        alias = "note",
        alias = "remark"
    )]
    notes: Option<String>,
}

/// 区分单条 JSON 元素是“完整 `models::Account` 备份”还是“简化账号对象”
fn is_full_account_json_object(item: &Value) -> bool {
    item.get("token")
        .and_then(Value::as_object)
        .and_then(|tok| tok.get("refresh_token"))
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

async fn import_json_items(raw: &str) -> Result<Vec<models::Account>, String> {
    let root: Value = serde_json::from_str(raw).map_err(|e| format!("JSON 格式错误: {}", e))?;
    let items: Vec<Value> = match root {
        Value::Array(arr) => arr,
        Value::Object(_) => vec![root],
        _ => return Err("JSON 顶层必须是对象或账号数组".to_string()),
    };

    let mut imported = Vec::new();
    let mut first_error: Option<String> = None;

    for item in items {
        // 1. 优先识别完整 models::Account 备份（完整保留原 token、quota、custom_label、notes，零额外云端查询）
        if is_full_account_json_object(&item) {
            match serde_json::from_value::<models::Account>(item.clone()) {
                Ok(full_account) => {
                    match modules::account::upsert_account_full(
                        full_account.email.clone(),
                        full_account.name.clone(),
                        full_account.token.clone(),
                        full_account.quota.clone(),
                        full_account.custom_label.clone(),
                        full_account.notes.clone(),
                        false,
                    ) {
                        Ok(mut saved) => {
                            if !full_account.enabled {
                                if let Ok(disabled_saved) =
                                    modules::account::set_account_enabled(&saved.id, false)
                                {
                                    saved = disabled_saved;
                                }
                            }
                            if saved.quota.is_none() {
                                sync_initial_quota_if_missing(&mut saved).await;
                            }
                            imported.push(saved);
                            continue;
                        }
                        Err(e) => {
                            modules::logger::log_error(&format!(
                                "导入完整账号备份失败 {}: {}",
                                full_account.email, e
                            ));
                            if first_error.is_none() {
                                first_error = Some(e);
                            }
                            continue;
                        }
                    }
                }
                Err(err) => {
                    modules::logger::log_warn(&format!(
                        "[Import] 完整 Account 解析失败，降级尝试简化格式: {}",
                        err
                    ));
                }
            }
        }

        // 2. 简化账号对象
        let simple: SimpleAccount = match serde_json::from_value(item) {
            Ok(s) => s,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(format!("解析账号条目失败: {}", err));
                }
                continue;
            }
        };

        let has_pending_status = simple
            .authorization_status
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| {
                value.eq_ignore_ascii_case("pending")
                    || value.eq_ignore_ascii_case("pending_oauth")
            });
        let refresh_token = simple
            .refresh_token
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        if simple.pending_oauth || has_pending_status || refresh_token.is_empty() {
            let Some(email) = simple
                .email
                .clone()
                .map(|s| s.trim().to_string())
                .filter(|v| v.contains('@'))
            else {
                continue;
            };
            match modules::account::create_pending_oauth_account(email, simple.notes) {
                Ok(account) => imported.push(account),
                Err(error) => {
                    modules::logger::log_error(&format!("保存待登录账号失败: {}", error));
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
            continue;
        }

        match modules::oauth::refresh_access_token(&refresh_token).await {
            Ok(token_response) => {
                let email = match simple
                    .email
                    .clone()
                    .map(|s| s.trim().to_string())
                    .filter(|v| !v.is_empty())
                {
                    Some(email) => email,
                    None => match modules::oauth::get_user_info(&token_response.access_token).await {
                        Ok(info) => info.email,
                        Err(error) => {
                            modules::logger::log_error(&format!(
                                "自动识别导入账号邮箱失败: {}",
                                error
                            ));
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                            continue;
                        }
                    },
                };
                let token = models::TokenData::new(
                    token_response.access_token,
                    token_response
                        .refresh_token
                        .filter(|v| !v.trim().is_empty())
                        .unwrap_or(refresh_token),
                    token_response.expires_in,
                    Some(email.clone()),
                    None,
                    None,
                )
                .with_oauth_metadata(token_response.oauth_client_key, token_response.id_token);

                match modules::account::upsert_account_full(
                    email.clone(),
                    None,
                    token,
                    None,
                    simple.custom_label,
                    simple.notes,
                    false,
                ) {
                    Ok(mut new_account) => {
                        sync_initial_quota_if_missing(&mut new_account).await;
                        imported.push(new_account);
                    }
                    Err(e) => {
                        modules::logger::log_error(&format!("保存账号失败 {}: {}", email, e));
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                    }
                }
            }
            Err(e) => {
                modules::logger::log_error(&format!(
                    "刷新 Token 失败 {}: {}",
                    simple.email.as_deref().unwrap_or("<auto>"),
                    e
                ));
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }

    if imported.is_empty() {
        if let Some(err) = first_error {
            return Err(err);
        }
    }
    Ok(imported)
}

/// 统一文本/备份导入入口：自动识别完整/简化 JSON、2~5 段 `----` 行、单/多行纯 Refresh Token
pub async fn import_from_json_logic(raw_content: String) -> Result<Vec<models::Account>, String> {
    let trimmed = raw_content.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("请输入 Refresh Token 或 JSON 备份内容".to_string());
    }

    // 1. JSON 格式（完整 Account 或简化对象/数组）
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        modules::logger::log_info("开始从 JSON 备份导入账号...");
        let imported = import_json_items(trimmed).await?;
        modules::logger::log_info(&format!("JSON 导入完成，共导入 {} 个账号", imported.len()));
        return Ok(imported);
    }

    // 2. 逐行识别：兼容 `----` 分隔行与纯 `1//...` Refresh Token 混合或批量粘贴
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut imported = Vec::new();
    let mut first_error: Option<String> = None;

    for (idx, line) in lines.iter().enumerate() {
        if line.contains("----") {
            match parse_delimited_account_line(line) {
                Ok(parsed) => match import_delimited_account_line(parsed).await {
                    Ok(acc) => imported.push(acc),
                    Err(err) => {
                        if first_error.is_none() {
                            first_error = Some(format!("第 {} 行导入失败: {}", idx + 1, err));
                        }
                    }
                },
                Err(err) => {
                    return Err(format!("第 {} 行{}", idx + 1, err));
                }
            }
        } else {
            match import_from_refresh_token((*line).to_string(), "Refresh Token 文本", false).await {
                Ok(mut acc) => {
                    sync_initial_quota_if_missing(&mut acc).await;
                    imported.push(acc);
                }
                Err(err) => {
                    modules::logger::log_warn(&format!(
                        "[Import] 第 {} 行 Refresh Token 导入失败: {}",
                        idx + 1,
                        err
                    ));
                    if first_error.is_none() {
                        first_error = Some(format!("第 {} 行导入失败: {}", idx + 1, err));
                    }
                }
            }
        }
    }

    if imported.is_empty() {
        return Err(first_error.unwrap_or_else(|| "未能导入任何有效账号".to_string()));
    }
    modules::logger::log_info(&format!("文本导入完成，共导入 {} 个账号", imported.len()));
    Ok(imported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_delimited_account_line_supports_2_to_5_segments() {
        let two = parse_delimited_account_line("alice@gmail.com----1//abc_token").unwrap();
        assert_eq!(two.email, "alice@gmail.com");
        assert_eq!(two.refresh_token.as_deref(), Some("1//abc_token"));

        let three_tok =
            parse_delimited_account_line("bob@gmail.com----pass----1//bob_token").unwrap();
        assert_eq!(three_tok.refresh_token.as_deref(), Some("1//bob_token"));

        let three_pending =
            parse_delimited_account_line("carol@gmail.com----pass----recovery@mail.com").unwrap();
        assert_eq!(three_pending.refresh_token, None);

        let four =
            parse_delimited_account_line("dave@gmail.com----p----r----1//dave_token").unwrap();
        assert_eq!(four.refresh_token.as_deref(), Some("1//dave_token"));

        let five =
            parse_delimited_account_line("eve@gmail.com----p----r----note----1//eve_token").unwrap();
        assert_eq!(five.refresh_token.as_deref(), Some("1//eve_token"));

        assert!(parse_delimited_account_line("only_one_part").is_err());
    }

    #[test]
    fn test_full_account_json_detection_prevents_simple_account_downgrade() {
        let token = models::TokenData::new(
            "ya29.access".into(),
            "1//refresh_full".into(),
            3600,
            Some("full@gmail.com".into()),
            None,
            None,
        );
        let full = models::Account::new("acc_1".into(), "full@gmail.com".into(), token);
        let full_val = serde_json::to_value(&full).unwrap();
        assert!(is_full_account_json_object(&full_val));

        let simple_val = serde_json::json!({
            "email": "simple@gmail.com",
            "refresh_token": "1//refresh_simple"
        });
        assert!(!is_full_account_json_object(&simple_val));
    }
}
