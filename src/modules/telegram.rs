//! AgyKit 内置零驻留 Telegram 独立控制面与全场景通知模块
//!
//! 特点：
//! - 关闭开关（或未配置 Token / Chat ID）时不启动任何后台协程、不分配轮询缓冲，零常驻运行内存；
//! - 首次启动长轮询先以 `offset=-1&timeout=0` 排空离线积压的历史指令，严禁一开开关误执行旧命令；
//! - 严格校验 `Chat ID` 白名单；所有通知与回执采用纯文本按 3800 字符安全分片，规避 MarkdownV2 转义报错丢消息；
//! - 支持 `/account`、`/account <序号|关键词>`、`/refresh <序号>`、`/status`、`/restart`、`/logs`、`/update`。

use crate::modules::{agy_command, antigravity_capsule, config, logger, process, quota};
use serde::Deserialize;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::oneshot;

const MAX_TG_MSG_CHARS: usize = 3800;

struct TelegramWorkerHandle {
    fingerprint: String,
    cancel_tx: Option<oneshot::Sender<()>>,
}

static TG_WORKER: OnceLock<Mutex<Option<TelegramWorkerHandle>>> = OnceLock::new();

#[derive(Debug, Deserialize)]
struct TgUpdatesResponse {
    ok: bool,
    #[serde(default)]
    result: Vec<TgUpdate>,
}

#[derive(Debug, Deserialize)]
struct TgUpdate {
    update_id: i64,
    #[serde(default)]
    message: Option<TgMessage>,
}

#[derive(Debug, Deserialize)]
struct TgMessage {
    chat: TgChat,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TgChat {
    id: i64,
}

fn worker_slot() -> &'static Mutex<Option<TelegramWorkerHandle>> {
    TG_WORKER.get_or_init(|| Mutex::new(None))
}

fn stop_worker_locked(slot: &mut Option<TelegramWorkerHandle>) {
    if let Some(mut handle) = slot.take() {
        if let Some(tx) = handle.cancel_tx.take() {
            let _ = tx.send(());
        }
        logger::log_info("[Telegram] 已停止内置 Telegram 控制面协程并释放运行状态");
    }
}

/// 根据当前配置同步 Telegram 控制面生命周期（关闭时立即停止，零后台协程、零内存占用）
pub fn sync_telegram_runtime() {
    let cfg = config::get_user_config();
    let token = config::get_telegram_bot_token();
    let chat_ids = config::parse_telegram_chat_ids(&cfg.telegram_chat_id);

    let Ok(mut slot) = worker_slot().lock() else {
        return;
    };

    if !cfg.telegram_enabled || token.trim().is_empty() || chat_ids.is_empty() {
        stop_worker_locked(&mut slot);
        return;
    }

    let fingerprint = format!(
        "{:x}:{:?}",
        md5::compute(token.as_bytes()),
        chat_ids
    );
    if slot
        .as_ref()
        .is_some_and(|h| h.fingerprint == fingerprint)
    {
        return;
    }

    stop_worker_locked(&mut slot);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    *slot = Some(TelegramWorkerHandle {
        fingerprint,
        cancel_tx: Some(cancel_tx),
    });

    crate::service::spawn(run_telegram_polling_loop(token, chat_ids, cancel_rx));
}

/// 程序退出时立即中止 Telegram 轮询协程
pub fn shutdown_telegram() {
    if let Ok(mut slot) = worker_slot().lock() {
        stop_worker_locked(&mut slot);
    }
}

/// 若已启用且配置了有效的 Bot Token 与白名单 Chat ID，则异步向全部白名单会话推送纯文本通知
pub fn notify_if_enabled(text: impl Into<String>) {
    let cfg = config::get_user_config();
    if !cfg.telegram_enabled {
        return;
    }
    let token = config::get_telegram_bot_token();
    let chat_ids = config::parse_telegram_chat_ids(&cfg.telegram_chat_id);
    if token.trim().is_empty() || chat_ids.is_empty() {
        return;
    }
    let message = text.into();
    crate::service::spawn(async move {
        for chat_id in chat_ids {
            if let Err(err) = send_plain_message(&token, chat_id, &message).await {
                logger::log_warn(&format!(
                    "[Telegram] 推送通知失败 (chat_id={}): {}",
                    chat_id, err
                ));
            }
        }
    });
}

/// 供设置页「测试推送」按钮校验 Token 与 Chat IDs 连通性
pub async fn send_test_notification(token: &str, chat_id_raw: &str) -> Result<String, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("请先填写 Telegram Bot Token".to_string());
    }
    let chat_ids = config::parse_telegram_chat_ids(chat_id_raw);
    if chat_ids.is_empty() {
        return Err("请填写有效的数字 Chat ID（多个可用英文逗号分隔）".to_string());
    }

    let text = format!(
        "✅ AgyKit v{} Telegram 控制面测试推送成功！\n发送 /acc 可查看账号状态与额度，发送 /status 可查看本机运行状态。",
        env!("CARGO_PKG_VERSION")
    );
    let mut sent = 0usize;
    let mut first_err: Option<String> = None;
    for chat_id in &chat_ids {
        match send_plain_message(token, *chat_id, &text).await {
            Ok(()) => sent += 1,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(format!("Chat ID {} 推送失败: {}", chat_id, err));
                }
            }
        }
    }
    if sent == 0 {
        return Err(first_err.unwrap_or_else(|| "测试推送失败，请检查网络代理、Bot Token 与 Chat ID".to_string()));
    }
    Ok(format!("测试消息已发送至 {} 个 Telegram 会话", sent))
}

fn split_message_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        current.push(ch);
        count += 1;
        if count >= max_chars {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn format_telegram_api_error(status: reqwest::StatusCode, body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    if lower.contains("chat not found") {
        return "未找到会话（请先在 Telegram 打开该机器人点击「Start / 开始」发送任意消息激活对话，并确认 Chat ID 不是机器人自身 ID）".to_string();
    }
    if lower.contains("bot was blocked by the user") {
        return "机器人已被该用户屏蔽，请在 Telegram 中解除屏蔽并重新发送 /start".to_string();
    }
    if status.as_u16() == 401 || lower.contains("unauthorized") {
        return "Bot Token 无效或已失效，请核对从 @BotFather 获取的完整 Token".to_string();
    }
    if lower.contains("user not found") || lower.contains("chat_id is empty") {
        return "Chat ID 无效，请填写正确的个人或群组数字 ID".to_string();
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(desc) = val.get("description").and_then(|v| v.as_str()) {
            return format!("HTTP {} - {}", status, desc);
        }
    }
    format!("HTTP {} - {}", status, body)
}

async fn send_plain_message(token: &str, chat_id: i64, text: &str) -> Result<(), String> {
    let client = crate::utils::http::shared_client();
    let url = format!("https://api.telegram.org/bot{}/sendMessage", token);
    for chunk in split_message_chunks(text, MAX_TG_MSG_CHARS) {
        let resp = client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "text": chunk,
                "disable_web_page_preview": true
            }))
            .send()
            .await
            .map_err(|e| format!("网络错误: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format_telegram_api_error(status, &body));
        }
    }
    Ok(())
}

async fn fetch_updates(
    token: &str,
    offset: Option<i64>,
    timeout_secs: u64,
) -> Result<Vec<TgUpdate>, String> {
    let client = crate::utils::http::shared_client();
    let mut url = format!(
        "https://api.telegram.org/bot{}/getUpdates?timeout={}&allowed_updates=%5B%22message%22%5D",
        token, timeout_secs
    );
    if let Some(off) = offset {
        url.push_str(&format!("&offset={}", off));
    }

    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(timeout_secs + 15))
        .send()
        .await
        .map_err(|e| format!("轮询网络异常: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        return Err(format!("Telegram API 返回 HTTP {}", status));
    }

    let parsed: TgUpdatesResponse = resp
        .json()
        .await
        .map_err(|e| format!("解析 Telegram 响应失败: {}", e))?;
    if !parsed.ok {
        return Err("Telegram API 返回 ok=false".to_string());
    }
    Ok(parsed.result)
}

async fn run_telegram_polling_loop(
    token: String,
    allowed_chat_ids: Vec<i64>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    logger::log_info(&format!(
        "[Telegram] 启动内置控制面长轮询（白名单会话数={}）",
        allowed_chat_ids.len()
    ));

    // 启动首轮排空离线期间积压的历史指令（offset=-1, timeout=0），严禁开机即误执行历史旧指令
    let mut next_offset: Option<i64> = None;
    let drain_res = tokio::select! {
        _ = &mut cancel_rx => return,
        res = fetch_updates(&token, Some(-1), 0) => res,
    };
    if let Ok(updates) = drain_res {
        if let Some(max_id) = updates.iter().map(|u| u.update_id).max() {
            next_offset = Some(max_id + 1);
            logger::log_info(&format!(
                "[Telegram] 启动已排空离线积压消息，起始 offset={}",
                max_id + 1
            ));
        }
    }

    let mut backoff_secs = 2u64;
    loop {
        let poll_res = tokio::select! {
            _ = &mut cancel_rx => break,
            res = fetch_updates(&token, next_offset, 25) => res,
        };

        match poll_res {
            Ok(updates) => {
                backoff_secs = 2;
                for upd in updates {
                    next_offset = Some(upd.update_id + 1);
                    let Some(msg) = upd.message else {
                        continue;
                    };
                    if !allowed_chat_ids.contains(&msg.chat.id) {
                        continue;
                    }
                    let Some(raw_text) = msg.text else {
                        continue;
                    };
                    let token_c = token.clone();
                    let chat_id = msg.chat.id;
                    crate::service::spawn(async move {
                        handle_authorized_command(&token_c, chat_id, &raw_text).await;
                    });
                }
            }
            Err(err) => {
                logger::log_warn(&format!(
                    "[Telegram] 长轮询失败（{}s 后重试）: {}",
                    backoff_secs, err
                ));
                let sleep_dur = Duration::from_secs(backoff_secs);
                backoff_secs = (backoff_secs * 2).min(30);
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    _ = tokio::time::sleep(sleep_dur) => {}
                }
            }
        }
    }
}

fn parse_bot_command(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let first_line = trimmed.lines().next()?.trim();
    let mut parts = first_line.splitn(2, char::is_whitespace);
    let head = parts.next()?.trim_start_matches('/');
    // 兼容 `/account@MyBotName` 格式
    let cmd = head.split('@').next()?.trim().to_ascii_lowercase();
    if cmd.is_empty() {
        return None;
    }
    let arg = parts.next().unwrap_or("").trim().to_string();
    Some((cmd, arg))
}

async fn handle_authorized_command(token: &str, chat_id: i64, raw_text: &str) {
    let Some((cmd, arg)) = parse_bot_command(raw_text) else {
        return;
    };

    match cmd.as_str() {
        "start" | "help" => {
            let help = format!(
                "AgyKit v{} 远程控制面指令：\n\
                 /acc - 查看所有账号状态、5h/Week 额度与倒计时（0 Token，兼容 /account）\n\
                 /acc <序号|关键词> - 切换账号并等待 10~30s 启动健康检查\n\
                 /refresh <序号> - 额度刷新指定冷账号（3 分钟冷却 + 满额跳过）\n\
                 /status - 查看 AgyKit/本地面板/Antigravity/当前账号四维状态（兼容 /statue）\n\
                 /restart - 优雅重启 Antigravity 客户端\n\
                 /logs - 查看最近 40 行脱敏运行日志\n\
                 /update - 检测官方更新提示（/update now 立即触发更新重启）",
                env!("CARGO_PKG_VERSION")
            );
            let _ = send_plain_message(token, chat_id, &help).await;
        }
        "acc" | "account" => handle_account_cmd(token, chat_id, &arg).await,
        "refresh" => handle_refresh_cmd(token, chat_id, &arg).await,
        "status" | "statue" => handle_status_cmd(token, chat_id).await,
        "restart" => handle_restart_cmd(token, chat_id).await,
        "logs" => handle_logs_cmd(token, chat_id).await,
        "update" => handle_update_cmd(token, chat_id, &arg).await,
        _ => {}
    }
}

fn format_telegram_accounts_list() -> String {
    let accounts = match crate::modules::list_accounts() {
        Ok(list) => list,
        Err(err) => return format!("❌ 读取本地账号库失败：{}", err),
    };
    if accounts.is_empty() {
        return "暂无已保存账号，请先在桌面端 AgyKit 添加账号。".to_string();
    }
    let current_id = crate::modules::get_current_account_id().ok().flatten();
    let label_states = quota::resolve_account_label_states(&accounts);
    let now_ts = chrono::Utc::now().timestamp();

    let mut lines = Vec::with_capacity(accounts.len() + 2);
    lines.push(format!("📋 AgyKit 账号状态（共 {} 个）", accounts.len()));

    for (idx, acc) in accounts.iter().enumerate() {
        let is_cur = current_id.as_deref() == Some(acc.id.as_str());
        let badge = label_states
            .get(&acc.id)
            .map(|st| st.display_label.as_str())
            .unwrap_or("Free");
        let health = quota::resolve_account_health_state(acc, is_cur);
        let mark = if is_cur { "★" } else { "·" };
        let note_suffix = acc
            .notes
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|n| format!(" [{}]", n))
            .unwrap_or_default();

        let (g_text, c_text) = match acc.quota.as_ref() {
            Some(q) => {
                let dq = quota::extract_display_quotas(q);
                let fmt_pair = |h5: Option<&crate::models::quota::ModelQuota>,
                                wk: Option<&crate::models::quota::ModelQuota>|
                 -> String {
                    let mut p = Vec::new();
                    if let Some(s) = h5 {
                        p.push(quota::project_bucket(quota::BucketKind::FiveHour, s, now_ts).inline_summary);
                    }
                    if let Some(s) = wk {
                        p.push(quota::project_bucket(quota::BucketKind::Weekly, s, now_ts).inline_summary);
                    }
                    if p.is_empty() {
                        "--".to_string()
                    } else {
                        p.join(" | ")
                    }
                };
                (
                    fmt_pair(dq.gemini_5h.as_ref(), dq.gemini_weekly.as_ref()),
                    fmt_pair(dq.claude_5h.as_ref(), dq.claude_weekly.as_ref()),
                )
            }
            None => ("--".to_string(), "--".to_string()),
        };

        let status_label = if !acc.enabled && !is_cur {
            format!("{}·未启用", health.label())
        } else {
            health.label().to_string()
        };

        lines.push(format!(
            "\n[{}] {} {}{} ({} | {})\n  Gemini: {}\n  Claude: {}",
            idx + 1,
            mark,
            acc.email,
            note_suffix,
            badge,
            status_label,
            g_text,
            c_text
        ));
    }
    lines.push("\n指令：/acc <序号> 切号 | /refresh <序号> 单点刷新冷号".to_string());
    lines.join("\n")
}

async fn handle_account_cmd(token: &str, chat_id: i64, arg: &str) {
    if arg.is_empty()
        || arg.eq_ignore_ascii_case("list")
        || arg.eq_ignore_ascii_case("ls")
    {
        let text = tokio::task::spawn_blocking(format_telegram_accounts_list)
            .await
            .unwrap_or_else(|_| "读取账号列表失败".to_string());
        let _ = send_plain_message(token, chat_id, &text).await;
        return;
    }

    let arg_owned = arg.to_string();
    let lookup_res = tokio::task::spawn_blocking(move || {
        let accounts = crate::modules::list_accounts()?;
        let current_id = crate::modules::get_current_account_id().ok().flatten();
        match agy_command::lookup_account_by_arg(&accounts, &arg_owned) {
            agy_command::AccountLookupResult::Matched(acc) => {
                if current_id.as_deref() == Some(acc.id.as_str()) {
                    return Err(format!("当前已在使用 {}，无需切换。", acc.email));
                }
                if acc.pending_oauth {
                    return Err(format!("账号 {} 尚未完成登录，无法切换。", acc.email));
                }
                if acc.disabled {
                    return Err(format!("账号 {} 当前为异常/禁用状态，请先在桌面端重新登录。", acc.email));
                }
                if !acc.enabled {
                    return Err(format!(
                        "账号 {} 当前未启用，请先在桌面端主面板开启启用圆点后再切换。",
                        acc.email
                    ));
                }
                Ok((acc.id.clone(), acc.email.clone()))
            }
            agy_command::AccountLookupResult::NoAccounts => {
                Err("暂无已保存账号。".to_string())
            }
            agy_command::AccountLookupResult::OutOfRange { index, total } => {
                Err(format!("序号 {} 超出范围（有效范围 1..={}）。", index, total))
            }
            agy_command::AccountLookupResult::NotFound(kw) => {
                Err(format!("未找到匹配 {} 的账号，可发送 /account 查看列表。", kw))
            }
            agy_command::AccountLookupResult::Ambiguous(kw, hits) => {
                let items: Vec<String> = hits
                    .into_iter()
                    .map(|(i, a)| format!("[{}] {}", i + 1, a.email))
                    .collect();
                Err(format!(
                    "关键词 {} 匹配到多个账号，请改用序号：\n{}",
                    kw,
                    items.join("\n")
                ))
            }
        }
    })
    .await
    .map_err(|e| format!("查询账号任务失败: {}", e))
    .and_then(|r| r);

    let (target_id, target_email) = match lookup_res {
        Ok(pair) => pair,
        Err(msg) => {
            let _ = send_plain_message(token, chat_id, &msg).await;
            return;
        }
    };

    let _ = send_plain_message(
        token,
        chat_id,
        &format!(
            "⏳ 正在切换至 {}，并执行 10~30s 客户端启动健康检查，请稍候…",
            target_email
        ),
    )
    .await;

    // 统一走 perform_switch_account_internal，内部会自动完成健康检查并统一向 TG 推送成败结果
    if let Err(err) = crate::service::perform_switch_account_internal(
        target_id,
        None,
        crate::service::SwitchTriggerSource::Telegram,
    )
    .await
    {
        logger::log_warn(&format!("[Telegram] 远程切号失败 ({}): {}", target_email, err));
    } else {
        crate::events::emit(crate::events::AppEvent::AccountsChanged);
    }
}

async fn handle_refresh_cmd(token: &str, chat_id: i64, arg: &str) {
    if arg.is_empty() {
        let _ = send_plain_message(
            token,
            chat_id,
            "用法：/refresh <序号|关键词>\n（仅支持单点刷新单个冷账号，受 3 分钟单号冷却与满额跳过保护）",
        )
        .await;
        return;
    }

    let arg_owned = arg.to_string();
    let target_res = tokio::task::spawn_blocking(move || {
        let accounts = crate::modules::list_accounts()?;
        match agy_command::lookup_account_by_arg(&accounts, &arg_owned) {
            agy_command::AccountLookupResult::Matched(acc) => {
                Ok((acc.id.clone(), acc.email.clone()))
            }
            agy_command::AccountLookupResult::OutOfRange { index, total } => {
                Err(format!("序号 {} 超出范围（1..={}）。", index, total))
            }
            agy_command::AccountLookupResult::NoAccounts => Err("暂无已保存账号。".to_string()),
            agy_command::AccountLookupResult::NotFound(kw) => {
                Err(format!("未找到匹配 {} 的账号。", kw))
            }
            agy_command::AccountLookupResult::Ambiguous(kw, _) => {
                Err(format!("关键词 {} 匹配到多个账号，请改用序号。", kw))
            }
        }
    })
    .await
    .map_err(|e| format!("查找账号失败: {}", e))
    .and_then(|r| r);

    let (target_id, target_email) = match target_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = send_plain_message(token, chat_id, &err).await;
            return;
        }
    };

    let reply = match crate::service::refresh_single_cold_account(target_id).await {
        Ok(crate::service::SingleRefreshOutcome::Updated(acc)) => {
            let now_ts = chrono::Utc::now().timestamp();
            let detail = match acc.quota.as_ref() {
                Some(q) => {
                    let dq = quota::extract_display_quotas(q);
                    let fmt = |h5: Option<&crate::models::quota::ModelQuota>,
                               wk: Option<&crate::models::quota::ModelQuota>| {
                        let mut v = Vec::new();
                        if let Some(s) = h5 {
                            v.push(quota::project_bucket(quota::BucketKind::FiveHour, s, now_ts).inline_summary);
                        }
                        if let Some(s) = wk {
                            v.push(quota::project_bucket(quota::BucketKind::Weekly, s, now_ts).inline_summary);
                        }
                        if v.is_empty() { "--".to_string() } else { v.join(" | ") }
                    };
                    format!(
                        "\nGemini: {}\nClaude: {}",
                        fmt(dq.gemini_5h.as_ref(), dq.gemini_weekly.as_ref()),
                        fmt(dq.claude_5h.as_ref(), dq.claude_weekly.as_ref())
                    )
                }
                None => String::new(),
            };
            format!("✅ 已刷新 {} 额度：{}", target_email, detail)
        }
        Ok(crate::service::SingleRefreshOutcome::Skipped(reason)) => {
            format!("ℹ️ 已跳过 {}：{}", target_email, reason)
        }
        Err(err) => format!("❌ 刷新 {} 失败：{}", target_email, err),
    };
    let _ = send_plain_message(token, chat_id, &reply).await;
}

async fn handle_status_cmd(token: &str, chat_id: i64) {
    let text = tokio::task::spawn_blocking(|| antigravity_capsule::collect_four_part_status(true))
        .await
        .unwrap_or_else(|_| "采集运行状态失败".to_string());

    let _ = send_plain_message(token, chat_id, &text).await;
}

async fn handle_restart_cmd(token: &str, chat_id: i64) {
    let _ = send_plain_message(token, chat_id, "⏳ 正在优雅重启 Antigravity 客户端…").await;
    let reply = match crate::service::relaunch_antigravity_with_capsule().await {
        Ok(pid) => {
            // 简单健康检查确认新进程稳定存活
            tokio::time::sleep(Duration::from_secs(4)).await;
            let alive = tokio::task::spawn_blocking(process::is_antigravity_running)
                .await
                .unwrap_or(false);
            if alive {
                format!("✅ Antigravity 已重启上线（PID: {}）", pid)
            } else {
                "⚠️ 已触发重启但 4 秒后未检测到 Antigravity 进程，请发送 /logs 查看详情。".to_string()
            }
        }
        Err(err) => format!("❌ 重启 Antigravity 失败：{}", err),
    };
    let _ = send_plain_message(token, chat_id, &reply).await;
}

async fn handle_logs_cmd(token: &str, chat_id: i64) {
    let text = tokio::task::spawn_blocking(|| match logger::read_recent_log_lines(40) {
        Ok(lines) => format!("📄 最近 40 行本地日志（已脱敏）：\n\n{}", lines),
        Err(err) => format!("❌ 读取日志失败：{}", err),
    })
    .await
    .unwrap_or_else(|_| "读取日志任务失败".to_string());
    let _ = send_plain_message(token, chat_id, &text).await;
}

async fn handle_update_cmd(token: &str, chat_id: i64, arg: &str) {
    if arg.eq_ignore_ascii_case("now") || arg.eq_ignore_ascii_case("apply") {
        let _ = send_plain_message(token, chat_id, "⏳ 正在点击官方 Restart to Update 按钮…").await;
        let reply = match antigravity_capsule::trigger_official_update_restart().await {
            Ok(msg) => format!("✅ {}", msg),
            Err(err) => format!("❌ 触发更新失败：{}", err),
        };
        let _ = send_plain_message(token, chat_id, &reply).await;
        return;
    }

    let reply = if antigravity_capsule::is_official_update_ready() {
        "🆕 检测到 Antigravity 右上角出现官方更新提示「Restart to Update →」！\n客户端空闲时将按设置自动更新，也可直接回复 /update now 立即触发更新重启。".to_string()
    } else if !antigravity_capsule::get_runtime_status().cdp_connected {
        "⚠️ 当前未连接到 Antigravity 客户端页面，无法检测右上角更新提示（可发送 /restart 重连）。".to_string()
    } else {
        "✅ 当前未检测到 Antigravity 官方更新提示。".to_string()
    };
    let _ = send_plain_message(token, chat_id, &reply).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bot_command_handles_bot_mention_and_args() {
        assert_eq!(
            parse_bot_command("/acc@AgyHelperBot 2"),
            Some(("acc".to_string(), "2".to_string()))
        );
        assert_eq!(
            parse_bot_command("/account@AgyHelperBot 2"),
            Some(("account".to_string(), "2".to_string()))
        );
        assert_eq!(
            parse_bot_command("  /refresh 3  "),
            Some(("refresh".to_string(), "3".to_string()))
        );
        assert_eq!(parse_bot_command("普通聊天消息"), None);
    }

    #[test]
    fn split_message_chunks_respects_unicode_char_bounds() {
        let s = "中".repeat(10);
        let parts = split_message_chunks(&s, 4);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].chars().count(), 4);
        assert_eq!(parts[2].chars().count(), 2);
    }

    #[test]
    fn format_telegram_api_error_translates_chat_not_found_and_401() {
        let msg = format_telegram_api_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#,
        );
        assert!(msg.contains("Start"));

        let unauth = format_telegram_api_error(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#,
        );
        assert!(unauth.contains("Bot Token"));
    }
}
