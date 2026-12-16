use crate::modules::{account, antigravity_capsule, config, logger, process, quota};
use serde::Deserialize;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::oneshot;

// Telegram 单条上限 4096 字符；留余量按 3800 字符分片，统一纯文本发送以规避 MarkdownV2 转义丢消息
const MAX_TG_MSG_CHARS: usize = 3800;

struct TelegramWorkerHandle {
    token: String,
    chat_ids: Vec<i64>,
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

pub fn sync_telegram_runtime() {
    let cfg = config::get_user_config();
    let chat_ids = if cfg.telegram_enabled {
        config::parse_telegram_chat_ids(&cfg.telegram_chat_id)
    } else {
        Vec::new()
    };

    if !cfg.telegram_enabled || chat_ids.is_empty() {
        if let Ok(mut slot) = worker_slot().lock() {
            stop_worker_locked(&mut slot);
        }
        return;
    }

    let token_raw = config::get_telegram_bot_token();
    let token_trimmed = token_raw.trim();

    let Ok(mut slot) = worker_slot().lock() else {
        return;
    };

    if token_trimmed.is_empty() {
        stop_worker_locked(&mut slot);
        return;
    }

    if slot
        .as_ref()
        .is_some_and(|h| h.token == token_trimmed && h.chat_ids == chat_ids)
    {
        return;
    }

    stop_worker_locked(&mut slot);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let token_owned = token_trimmed.to_string();
    *slot = Some(TelegramWorkerHandle {
        token: token_owned.clone(),
        chat_ids: chat_ids.clone(),
        cancel_tx: Some(cancel_tx),
    });

    crate::service::spawn(run_telegram_polling_loop(token_owned, chat_ids, cancel_rx));
}

pub fn shutdown_telegram() {
    if let Ok(mut slot) = worker_slot().lock() {
        stop_worker_locked(&mut slot);
    }
}

pub fn notify_if_enabled(text: impl Into<String>) {
    let cfg = config::get_user_config();
    if !cfg.telegram_enabled {
        return;
    }
    let chat_ids = config::parse_telegram_chat_ids(&cfg.telegram_chat_id);
    if chat_ids.is_empty() {
        return;
    }
    let message = text.into();
    crate::service::spawn(async move {
        let token = tokio::task::spawn_blocking(config::get_telegram_bot_token)
            .await
            .unwrap_or_default();
        let token = token.trim();
        if token.is_empty() {
            return;
        }
        for chat_id in chat_ids {
            if let Err(err) = send_plain_message(token, chat_id, &message).await {
                logger::log_warn(&format!(
                    "[Telegram] 推送通知失败 (chat_id={}): {}",
                    chat_id, err
                ));
            }
        }
    });
}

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
        return Err(first_err.unwrap_or_else(|| {
            "测试推送失败，请检查网络代理、Bot Token 与 Chat ID".to_string()
        }));
    }
    Ok(format!("测试消息已发送至 {} 个 Telegram 会话", sent))
}

fn split_message_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut cur_len = 0usize;

    for line in text.split('\n') {
        let line_len = line.chars().count();
        if line_len > max_chars {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                cur_len = 0;
            }
            let mut part = String::new();
            let mut part_len = 0usize;
            for ch in line.chars() {
                part.push(ch);
                part_len += 1;
                if part_len >= max_chars {
                    chunks.push(std::mem::take(&mut part));
                    part_len = 0;
                }
            }
            if !part.is_empty() {
                current = part;
                cur_len = part_len;
            }
            continue;
        }

        let added = if current.is_empty() {
            line_len
        } else {
            line_len + 1
        };
        if !current.is_empty() && cur_len + added > max_chars {
            chunks.push(std::mem::take(&mut current));
            cur_len = 0;
        }
        if !current.is_empty() {
            current.push('\n');
            cur_len += 1;
        }
        current.push_str(line);
        cur_len += line_len;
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
            .map_err(|e| format!("网络错误: {}", e.without_url()))?;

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
        .map_err(|e| format!("轮询网络异常: {}", e.without_url()))?;

    if !resp.status().is_success() {
        let status = resp.status();
        return Err(format!("Telegram API 返回 HTTP {}", status));
    }

    let parsed: TgUpdatesResponse = resp
        .json()
        .await
        .map_err(|e| format!("解析 Telegram 响应失败: {}", e.without_url()))?;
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

    // 启动阶段必须先成功完成一次 offset=-1&timeout=0 排空离线积压更新，避免开机代理延迟导致重放历史指令
    let mut next_offset: Option<i64> = None;
    let mut drained = false;
    let mut backoff_secs = 2u64;

    loop {
        let poll_res = if !drained {
            tokio::select! {
                _ = &mut cancel_rx => break,
                res = fetch_updates(&token, Some(-1), 0) => res,
            }
        } else {
            tokio::select! {
                _ = &mut cancel_rx => break,
                res = fetch_updates(&token, next_offset, 25) => res,
            }
        };

        match poll_res {
            Ok(updates) if !drained => {
                drained = true;
                backoff_secs = 2;
                if let Some(max_id) = updates.iter().map(|u| u.update_id).max() {
                    next_offset = Some(max_id + 1);
                    logger::log_info(&format!(
                        "[Telegram] 启动已排空离线积压消息，起始 offset={}",
                        max_id + 1
                    ));
                }
            }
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
                    "[Telegram] {}失败（{}s 后重试）: {}",
                    if drained { "长轮询" } else { "启动排空积压消息" },
                    backoff_secs,
                    err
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
    // 剥离群聊中的 @BotName 后缀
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
                 /acc <序号|关键词> - 纯本地快照切换账号并等待 10~20s 启动健康检查\n\
                 /refresh - 强刷当前活跃账号额度并回报账号列表\n\
                 /enable_all - 一键启用全部已停用账号\n\
                 /status - 查看本地面板/Antigravity/当前账号运行状态（兼容 /statue）\n\
                 /restart - 优雅重启 Antigravity 客户端\n\
                 /logs - 查看最近 30 条精简运行日志",
                env!("CARGO_PKG_VERSION")
            );
            let _ = send_plain_message(token, chat_id, &help).await;
        }
        "acc" | "account" => handle_account_cmd(token, chat_id, &arg).await,
        "refresh" => handle_refresh_cmd(token, chat_id).await,
        "enable_all" => handle_enable_all_cmd(token, chat_id).await,
        "status" | "statue" => handle_status_cmd(token, chat_id).await,
        "restart" => handle_restart_cmd(token, chat_id).await,
        "logs" => handle_logs_cmd(token, chat_id).await,
        _ => {}
    }
}

fn format_telegram_accounts_list() -> String {
    let accounts = match crate::modules::list_accounts() {
        Ok(list) => list,
        Err(err) => return format!("❌ 读取本地账号库失败：{}", err),
    };
    let current_id = crate::modules::get_current_account_id().ok().flatten();
    format_telegram_accounts_list_from(
        &accounts,
        current_id.as_deref(),
        chrono::Utc::now().timestamp(),
    )
}

fn format_telegram_accounts_list_from(
    accounts: &[crate::models::Account],
    current_id: Option<&str>,
    now_ts: i64,
) -> String {
    if accounts.is_empty() {
        return "暂无已保存账号，请先在桌面端 AgyKit 添加账号。".to_string();
    }
    let label_states = quota::resolve_account_label_states(accounts);

    let mut lines = Vec::with_capacity(accounts.len() + 2);
    lines.push(format!("📋 AgyKit 账号状态（共 {} 个）", accounts.len()));

    for (idx, acc) in accounts.iter().enumerate() {
        let is_cur = current_id == Some(acc.id.as_str());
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
                    let wk_proj =
                        wk.map(|s| quota::project_bucket(quota::BucketKind::Weekly, s, now_ts));
                    let mut p = Vec::new();
                    if quota::should_display_five_hour_bucket(wk_proj.as_ref()) {
                        if let Some(s) = h5 {
                            p.push(
                                quota::project_bucket(quota::BucketKind::FiveHour, s, now_ts)
                                    .inline_summary,
                            );
                        }
                    }
                    if let Some(proj) = wk_proj {
                        p.push(proj.inline_summary);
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

        let status_label = health.label();

        lines.push(format!(
            "\n[{}] {} {}{} ({} | {})\n  G: {}\n  C: {}",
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
    lines.push(
        "\n指令：/acc <序号|关键词> 切号 | /refresh 刷新额度 | /enable_all 全部启用 | /status 查看状态"
            .to_string(),
    );
    lines.join("\n")
}

async fn handle_account_cmd(token: &str, chat_id: i64, arg: &str) {
    if arg.is_empty() || arg.eq_ignore_ascii_case("list") || arg.eq_ignore_ascii_case("ls") {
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
        match account::lookup_account_by_arg(&accounts, &arg_owned) {
            account::AccountLookupResult::Matched(acc) => {
                if current_id.as_deref() == Some(acc.id.as_str()) {
                    return Err(format!("当前已在使用 {}，无需切换。", acc.email));
                }
                if !acc.enabled {
                    return Err(format!(
                        "账号 {} 当前已停用，可发送 /enable_all 启用全部账号，或在桌面端主面板开启启用圆点后再切换。",
                        acc.email
                    ));
                }
                Ok((acc.id.clone(), acc.email.clone()))
            }
            account::AccountLookupResult::NoAccounts => Err("暂无已保存账号。".to_string()),
            account::AccountLookupResult::OutOfRange { index, total } => {
                Err(format!("序号 {} 超出范围（有效范围 1..={}）。", index, total))
            }
            account::AccountLookupResult::NotFound(kw) => {
                Err(format!("未找到匹配 {} 的账号，可发送 /account 查看列表。", kw))
            }
            account::AccountLookupResult::Ambiguous(kw, hits) => {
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

    if let Some(rem_secs) = crate::service::account_switch_cooldown_remaining_secs() {
        let _ = send_plain_message(
            token,
            chat_id,
            &format!(
                "⏳ 切号冷却中（1 分钟内禁止连续切号），请在 {} 秒后再试。",
                rem_secs
            ),
        )
        .await;
        return;
    }

    let _ = send_plain_message(
        token,
        chat_id,
        &format!(
            "⏳ 正在切换至 {}，并执行 10~20s 客户端启动健康检查，请稍候…",
            target_email
        ),
    )
    .await;

    // 健康检查、AccountsChanged 事件及成功/失败通知均由 perform_switch_account_internal 内部统一分发
    if let Err(err) = crate::service::perform_switch_account_internal(
        target_id,
        crate::service::SwitchTriggerSource::Telegram,
    )
    .await
    {
        logger::log_warn(&format!("[Telegram] 远程切号失败 ({}): {}", target_email, err));
    }
}

async fn handle_refresh_cmd(token: &str, chat_id: i64) {
    let reply = match antigravity_capsule::request_force_quota_refresh().await {
        Ok(msg) => {
            let list_text = tokio::task::spawn_blocking(format_telegram_accounts_list)
                .await
                .unwrap_or_else(|_| "读取账号列表失败".to_string());
            let prefix = if msg.contains("稍后") {
                format!("⏳ {}", msg)
            } else {
                format!("✅ {}", msg)
            };
            format!("{}\n\n{}", prefix, list_text)
        }
        Err(err) => format!("❌ 刷新额度失败：{}", err),
    };
    let _ = send_plain_message(token, chat_id, &reply).await;
}

async fn handle_enable_all_cmd(token: &str, chat_id: i64) {
    let res = tokio::task::spawn_blocking(crate::modules::account::enable_all_accounts)
        .await
        .map_err(|e| format!("启用账号任务失败: {}", e))
        .and_then(|inner| inner);
    let reply = match res {
        Ok((_, 0)) => "暂无已保存账号，请先在桌面端 AgyKit 添加账号。".to_string(),
        Ok((newly_enabled, total)) => {
            antigravity_capsule::reset_auto_rotate_circuit_breaker();
            antigravity_capsule::wake_capsule_now();
            crate::events::emit(crate::events::AppEvent::AccountsChanged);
            if newly_enabled > 0 {
                format!(
                    "✅ 已启用 {} 个停用账号（当前共 {} 个账号全部启用）。",
                    newly_enabled, total
                )
            } else {
                format!("ℹ️ 全部 {} 个账号均已处于启用状态。", total)
            }
        }
        Err(err) => format!("❌ 启用全部账号失败：{}", err),
    };
    let _ = send_plain_message(token, chat_id, &reply).await;
}

async fn handle_status_cmd(token: &str, chat_id: i64) {
    let text = tokio::task::spawn_blocking(antigravity_capsule::collect_status_summary)
        .await
        .unwrap_or_else(|_| "采集运行状态失败".to_string());

    let _ = send_plain_message(token, chat_id, &text).await;
}

async fn handle_restart_cmd(token: &str, chat_id: i64) {
    let _ = send_plain_message(token, chat_id, "⏳ 正在优雅重启 Antigravity 客户端…").await;
    let reply = match crate::service::restart_antigravity_client().await {
        Ok(pid) => {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let alive = tokio::task::spawn_blocking(process::is_antigravity_running)
                .await
                .unwrap_or(false);
            if alive {
                format!("✅ Antigravity 已重启上线（PID: {}）", pid)
            } else {
                "⚠️ 已触发重启但 4 秒后未检测到 Antigravity 进程，请发送 /logs 查看详情。"
                    .to_string()
            }
        }
        Err(err) => format!("❌ 重启 Antigravity 失败：{}", err),
    };
    let _ = send_plain_message(token, chat_id, &reply).await;
}

fn extract_kv_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{}=", key);
    let idx = text.find(&needle)?;
    let rest = &text[idx + needle.len()..];
    let val = rest.split(',').next().unwrap_or(rest).trim();
    (!val.is_empty()).then_some(val)
}

fn parse_log_line_parts(line: &str) -> Option<(&str, &str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_ws = trimmed.find(char::is_whitespace)?;
    let ts = &trimmed[..split_ws];
    let t_pos = ts.find('T')?;
    let time_part = ts.get(t_pos + 1..t_pos + 9)?;
    let after_ts = trimmed[split_ws..].trim_start();
    let lvl_end = after_ts.find(char::is_whitespace)?;
    let level = &after_ts[..lvl_end];
    let msg = after_ts[lvl_end..].trim();
    if msg.is_empty() {
        return None;
    }
    Some((time_part, level, msg))
}

fn is_tg_log_noise_info(msg: &str) -> bool {
    msg == "日志系统已完成初始化"
        || msg.starts_with("日志清理完成：")
        || msg.starts_with("[Telegram] 启动已排空离线积压消息")
        || msg.starts_with("[Process] 正在关闭 Antigravity 客户端进程")
        || msg.starts_with("[Switch] 已回存原热账号最新三端本地快照")
        || msg.starts_with("[Antigravity 2.0] 原样恢复本地黑盒桌面凭据快照")
        || msg.starts_with("[DB] 已原样事务还原 state.vscdb 黑盒认证快照")
        || msg.starts_with("[Process] 已启动原版 Antigravity 客户端:")
}

fn compact_tg_info_message(msg: &str) -> String {
    if let Some(rest) = msg.strip_prefix("[Switch] 开始纯本地快照切号:") {
        let target = extract_kv_field(rest, "target").unwrap_or("--");
        let source = extract_kv_field(rest, "source").unwrap_or("未知来源");
        return format!("[切号] 开始 → {}（{}）", target, source);
    }
    if let Some(rest) = msg.strip_prefix("[Switch] 纯本地快照切号完成:") {
        let target = extract_kv_field(rest, "target").unwrap_or("--");
        let source = extract_kv_field(rest, "source").unwrap_or("未知来源");
        let total_s = extract_kv_field(rest, "total_s").unwrap_or("?");
        let health = match extract_kv_field(rest, "health").unwrap_or("") {
            "进程存活且本地凭据身份已对齐" => "凭据已对齐",
            other if !other.is_empty() => other,
            _ => "已完成",
        };
        return format!(
            "[切号] 完成 → {}（{}s，{}，{}）",
            target, total_s, source, health
        );
    }
    if msg.starts_with("AgyKit v") && msg.contains("启动") {
        let ver = msg.split_whitespace().nth(1).unwrap_or("v?");
        return format!("[启动] AgyKit {}", ver);
    }
    if let Some(rest) = msg.strip_prefix("[Telegram] 启动内置控制面长轮询（白名单会话数=")
    {
        let cnt = rest.trim_end_matches('）');
        return format!("[TG] 控制面已启动（白名单 {}）", cnt);
    }
    if msg == "[Telegram] 已停止内置 Telegram 控制面协程并释放运行状态" {
        return "[TG] 控制面已停止".to_string();
    }
    if let Some(rest) = msg.strip_prefix("[Process] 已同步桌面跟随启动快捷方式") {
        let state = if rest.contains("mode=enable") {
            "开启"
        } else if rest.contains("mode=disable") {
            "关闭"
        } else {
            "已同步"
        };
        return format!("[启动] 跟随启动快捷方式已同步（{}）", state);
    }
    msg.to_string()
}

fn format_telegram_logs(raw: &str, max_entries: usize) -> String {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let Some((time_hms, level, msg)) = parse_log_line_parts(line) else {
            continue;
        };
        match level {
            "WARN" => entries.push(format!("{} ⚠ {}", time_hms, msg)),
            "ERROR" => entries.push(format!("{} ✖ {}", time_hms, msg)),
            "INFO" => {
                if is_tg_log_noise_info(msg) {
                    continue;
                }
                entries.push(format!("{} {}", time_hms, compact_tg_info_message(msg)));
            }
            _ => {}
        }
    }
    if entries.is_empty() {
        return "📄 最近日志\n\n暂无关键运行日志".to_string();
    }
    let keep = max_entries.max(1);
    let start = entries.len().saturating_sub(keep);
    let selected = &entries[start..];
    format!(
        "📄 最近日志（共 {} 条）\n\n{}",
        selected.len(),
        selected.join("\n")
    )
}

async fn handle_logs_cmd(token: &str, chat_id: i64) {
    let text = tokio::task::spawn_blocking(|| match logger::read_recent_log_lines(200) {
        Ok(raw) => format_telegram_logs(&raw, 30),
        Err(err) => format!("❌ 读取日志失败：{}", err),
    })
    .await
    .unwrap_or_else(|_| "读取日志任务失败".to_string());
    let _ = send_plain_message(token, chat_id, &text).await;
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
            parse_bot_command("  /status  "),
            Some(("status".to_string(), String::new()))
        );
        assert_eq!(
            parse_bot_command("/refresh"),
            Some(("refresh".to_string(), String::new()))
        );
        assert_eq!(
            parse_bot_command("/enable_all@AgyHelperBot"),
            Some(("enable_all".to_string(), String::new()))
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

    #[test]
    fn format_telegram_logs_compacts_time_filters_noise_and_keeps_warnings() {
        let raw = "\
2026-12-03T16:46:17.012895900+08:00  INFO [Switch] 开始纯本地快照切号: source=主窗口手动, target=li***9@g***l.com, client_running=true
2026-12-03T16:46:17.035192500+08:00  INFO [Process] 正在关闭 Antigravity 客户端进程 (count=11)
2026-12-03T16:46:17.613500600+08:00  INFO [Switch] 已回存原热账号最新三端本地快照: bl***0@g***l.com
2026-12-03T16:46:31.966069600+08:00  INFO [Switch] 纯本地快照切号完成: source=主窗口手动, target=li***9@g***l.com, total_s=15.0, health=进程存活且本地凭据身份已对齐
2026-12-03T18:19:22.100803600+08:00  INFO 日志系统已完成初始化
2026-12-03T18:19:22.126571200+08:00  INFO AgyKit v1.2.0 (Slint 纯 Rust 原生版) 启动... (follow_launch=false, cli_switch=false)
2026-12-03T18:19:22.187692600+08:00  INFO [Telegram] 启动内置控制面长轮询（白名单会话数=1）
2026-12-03T18:19:23.681505+08:00  INFO [Telegram] 启动已排空离线积压消息，起始 offset=728061257
2026-12-03T18:19:25.100000+08:00  WARN [Telegram] 长轮询失败（2s 后重试）: timeout
2026-12-03T18:19:26.183117800+08:00  INFO";

        let formatted = format_telegram_logs(raw, 30);
        assert!(!formatted.contains("2026-12-03"));
        assert!(!formatted.contains("+08:00"));
        assert!(!formatted.contains("正在关闭 Antigravity"));
        assert!(!formatted.contains("日志系统已完成初始化"));
        assert!(!formatted.contains("offset="));
        assert!(formatted.contains("16:46:17 [切号] 开始 → li***9@g***l.com（主窗口手动）"));
        assert!(formatted.contains(
            "16:46:31 [切号] 完成 → li***9@g***l.com（15.0s，主窗口手动，凭据已对齐）"
        ));
        assert!(formatted.contains("18:19:22 [启动] AgyKit v1.2.0"));
        assert!(formatted.contains("18:19:22 [TG] 控制面已启动（白名单 1）"));
        assert!(formatted.contains("18:19:25 ⚠ [Telegram] 长轮询失败（2s 后重试）: timeout"));
        assert!(!formatted.ends_with("INFO"));
    }

    #[test]
    fn format_telegram_accounts_list_uses_compact_g_c_and_hides_five_hour_on_weekly_zero_or_reset()
    {
        let base = 1_700_000_000i64;
        let past = chrono::DateTime::from_timestamp(base - 60, 0)
            .unwrap()
            .to_rfc3339();
        let wk_future = chrono::DateTime::from_timestamp(base + 30 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let token = crate::models::TokenData::new(
            "a".into(),
            "r".into(),
            3600,
            Some("gm@gmail.com".into()),
            None,
        );
        let mut acc = crate::models::Account::new("a1".into(), "gm@gmail.com".into(), token);
        acc.custom_label = Some("Pro".into());
        let mut q = crate::models::QuotaData::new();
        q.subscription_tier = Some("g1-pro-tier".into());
        q.has_paid_pro_lock = Some(false);
        q.add_model("gemini-weekly".into(), None, 0, past);
        q.add_model("gemini-5h".into(), None, 100, String::new());
        q.add_model("3p-weekly".into(), None, 0, wk_future);
        q.add_model("3p-5h".into(), None, 100, String::new());
        acc.quota = Some(q);

        let text = format_telegram_accounts_list_from(&[acc], Some("a1"), base);
        assert!(text.contains("\n  G: Week 已重置\n"));
        assert!(text.contains("\n  C: Week 0% (1d6h)"));
        assert!(!text.contains("Gemini:"));
        assert!(!text.contains("Claude:"));
        assert!(!text.contains("5h "));
        assert!(text.contains("/refresh"));
        assert!(text.contains("/enable_all"));
    }
}
