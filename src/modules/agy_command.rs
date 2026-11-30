//! Antigravity `/account` 零 Token 纯 `PreInvocation` Hook 处理器与配置维护模块
//!
//! - 纯 `PreInvocation` Hook：在模型调用前本地拦截 `/account` 命令，0 Token 消耗；
//! - 严禁写入 `~/.gemini/config/skills/account/SKILL.md`（并主动清理历史遗留文件），防止每轮对话向云端系统提示词泄露辅助工具痕迹；
//! - 支持在设置页一键开关（关闭时精准摘除 `hooks.json` 的 `agykit-account` 项并删除转发脚本）；
//! - 脱离宿主进程拉起 `AgyKit.exe` 时强制 `Stdio::null()`，彻底杜绝 Electron 主进程 `EPIPE` 弹窗。

use crate::models::Account;
use crate::modules::quota::{
    extract_display_quotas, project_bucket, resolve_account_health_state,
    resolve_account_label_states, BucketKind,
};
use serde::Deserialize;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;
#[cfg(target_os = "windows")]
const DETACHED_PROCESS: u32 = 0x00000008;
#[cfg(target_os = "windows")]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
#[cfg(target_os = "windows")]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x01000000;

pub const HOOK_ACCOUNT_ARG: &str = "--hook-account";
pub const SWITCH_ACCOUNT_ARG: &str = "--switch-account";
pub const RESUME_CONV_ARG: &str = "--resume-conv";
const HOOK_KEY: &str = "agykit-account";
const HOOK_WRAPPER_FILE: &str = "agykit-hook.cmd";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreInvocationInput {
    #[serde(default)]
    invocation_num: u64,
    #[serde(default)]
    last_user_input: String,
    #[serde(default, alias = "conversation_id")]
    conversation_id: String,
}

#[derive(Debug, PartialEq, Eq)]
enum AccountCommand {
    List,
    SwitchTarget(String),
    Status,
}

#[derive(Debug)]
enum MatchResult<'a> {
    Matched(&'a Account),
    NoAccounts,
    OutOfRange { index: usize, total: usize },
    NotFound(String),
    Ambiguous(String, Vec<(usize, &'a Account)>),
}

/// 从命令行参数中提取 `--switch-account <id>` 或 `--switch-account=<id>`
pub fn parse_switch_account_arg(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == SWITCH_ACCOUNT_ARG {
            return iter
                .next()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if let Some(rest) = arg.strip_prefix("--switch-account=") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// 从命令行参数中提取 `--resume-conv <uuid>` 或 `--resume-conv=<uuid>`
pub fn parse_resume_conv_arg(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == RESUME_CONV_ARG {
            return iter
                .next()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if let Some(rest) = arg.strip_prefix("--resume-conv=") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// 清洗用户输入并解析 `/acc` 或 `/status`（兼容 `/statue`）指令（不匹配则返回 None，由调用方原样放行）
fn parse_account_command(raw_input: &str) -> Option<AccountCommand> {
    let cleaned = strip_user_request_wrapper(raw_input).trim();
    if cleaned.is_empty() {
        return None;
    }

    // 仅匹配首行精确指令，避免误伤 `/accept`、`/access`、`/statues` 等词
    let first_line = cleaned.lines().next()?.trim();
    let mut chars = first_line.chars();
    if chars.next()? != '/' {
        return None;
    }
    let rest_after_slash = chars.as_str();
    let split_pos = rest_after_slash
        .find(|c: char| c.is_whitespace())
        .unwrap_or(rest_after_slash.len());
    let cmd_name = &rest_after_slash[..split_pos];
    let arg = rest_after_slash[split_pos..].trim();

    if cmd_name.eq_ignore_ascii_case("status") || cmd_name.eq_ignore_ascii_case("statue") {
        if arg.is_empty() {
            return Some(AccountCommand::Status);
        }
        return None;
    }

    if !cmd_name.eq_ignore_ascii_case("acc") {
        return None;
    }

    if arg.is_empty()
        || arg.eq_ignore_ascii_case("list")
        || arg.eq_ignore_ascii_case("ls")
        || arg.eq_ignore_ascii_case("help")
        || arg == "?"
    {
        return Some(AccountCommand::List);
    }

    Some(AccountCommand::SwitchTarget(arg.to_string()))
}

fn strip_user_request_wrapper(raw: &str) -> &str {
    let s = raw.trim();
    let without_open = s.strip_prefix("<USER_REQUEST>").unwrap_or(s);
    if let Some(idx) = without_open.find("</USER_REQUEST>") {
        without_open[..idx].trim()
    } else {
        without_open.trim()
    }
}

fn format_group_quota_brief(
    h5: Option<&crate::models::quota::ModelQuota>,
    wk: Option<&crate::models::quota::ModelQuota>,
    now_ts: i64,
) -> String {
    let mut parts = Vec::new();
    if let Some(slot) = h5 {
        parts.push(project_bucket(BucketKind::FiveHour, slot, now_ts).inline_summary);
    }
    if let Some(slot) = wk {
        parts.push(project_bucket(BucketKind::Weekly, slot, now_ts).inline_summary);
    }
    if parts.is_empty() {
        "--".to_string()
    } else {
        parts.join(" / ")
    }
}

/// 统一格式化账号列表文本（本地纯视图投影，自动将过点冷号标为“已重置”）
pub fn format_accounts_plain(accounts: &[Account], current_id: Option<&str>) -> String {
    if accounts.is_empty() {
        return "暂无已保存的 Antigravity 账号，请先在 AgyKit 主窗口中添加账号。".to_string();
    }

    let now_ts = chrono::Utc::now().timestamp();
    let label_states = resolve_account_label_states(accounts);
    let mut items = Vec::with_capacity(accounts.len());

    for (idx, acc) in accounts.iter().enumerate() {
        let is_current = current_id.is_some_and(|cid| cid == acc.id);
        let badge = label_states
            .get(&acc.id)
            .map(|st| st.display_label.as_str())
            .unwrap_or("Free");
        let health = resolve_account_health_state(acc, is_current);

        let (g_str, c_str) = match acc.quota.as_ref() {
            Some(q) => {
                let dq = extract_display_quotas(q);
                (
                    format_group_quota_brief(dq.gemini_5h.as_ref(), dq.gemini_weekly.as_ref(), now_ts),
                    format_group_quota_brief(dq.claude_5h.as_ref(), dq.claude_weekly.as_ref(), now_ts),
                )
            }
            None => ("--".to_string(), "--".to_string()),
        };

        let mut name = if is_current {
            format!("★ {}", acc.email)
        } else {
            acc.email.clone()
        };
        if let Some(note) = acc
            .notes
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            name.push_str(&format!(" [{}]", note));
        }

        let status_label = if !acc.enabled && !is_current {
            format!("{}·未启用", health.label())
        } else {
            health.label().to_string()
        };

        items.push(format!(
            "【{}】{}（{} | {} | G: {} | C: {}）",
            idx + 1,
            name,
            badge,
            status_label,
            g_str,
            c_str
        ));
    }

    format!(
        "AgyKit 账号列表（共 {} 个）：{}。发送 /acc 序号 或 /acc 关键词 切换。",
        accounts.len(),
        items.join("；")
    )
}

/// 供 Hook 与 Telegram `/account <序号|关键词>` 共用的目标账号匹配结果
#[derive(Debug)]
pub enum AccountLookupResult<'a> {
    Matched(&'a Account),
    NoAccounts,
    OutOfRange { index: usize, total: usize },
    NotFound(String),
    Ambiguous(String, Vec<(usize, &'a Account)>),
}

pub fn lookup_account_by_arg<'a>(accounts: &'a [Account], raw_arg: &str) -> AccountLookupResult<'a> {
    if accounts.is_empty() {
        return AccountLookupResult::NoAccounts;
    }
    let arg = raw_arg.trim();
    if let Ok(num) = arg.parse::<usize>() {
        if num >= 1 && num <= accounts.len() {
            return AccountLookupResult::Matched(&accounts[num - 1]);
        }
        return AccountLookupResult::OutOfRange {
            index: num,
            total: accounts.len(),
        };
    }

    let needle = arg.to_ascii_lowercase();
    let exact: Vec<(usize, &Account)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            let email_lower = a.email.to_ascii_lowercase();
            let prefix = email_lower.split('@').next().unwrap_or("");
            let note_lower = a
                .notes
                .as_deref()
                .map(|n| n.trim().to_ascii_lowercase())
                .unwrap_or_default();
            email_lower == needle
                || prefix == needle
                || (!note_lower.is_empty() && note_lower == needle)
        })
        .collect();
    if exact.len() == 1 {
        return AccountLookupResult::Matched(exact[0].1);
    }
    if exact.len() > 1 {
        return AccountLookupResult::Ambiguous(arg.to_string(), exact);
    }

    let fuzzy: Vec<(usize, &Account)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            let email_lower = a.email.to_ascii_lowercase();
            let note_lower = a
                .notes
                .as_deref()
                .map(|n| n.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let id_lower = a.id.to_ascii_lowercase();
            email_lower.contains(&needle)
                || (!note_lower.is_empty() && note_lower.contains(&needle))
                || id_lower.starts_with(&needle)
        })
        .collect();
    match fuzzy.len() {
        0 => AccountLookupResult::NotFound(arg.to_string()),
        1 => AccountLookupResult::Matched(fuzzy[0].1),
        _ => AccountLookupResult::Ambiguous(arg.to_string(), fuzzy),
    }
}

fn match_switch_target<'a>(accounts: &'a [Account], cmd: &AccountCommand) -> MatchResult<'a> {
    match cmd {
        AccountCommand::List | AccountCommand::Status => MatchResult::NoAccounts,
        AccountCommand::SwitchTarget(raw_arg) => match lookup_account_by_arg(accounts, raw_arg) {
            AccountLookupResult::Matched(a) => MatchResult::Matched(a),
            AccountLookupResult::NoAccounts => MatchResult::NoAccounts,
            AccountLookupResult::OutOfRange { index, total } => {
                MatchResult::OutOfRange { index, total }
            }
            AccountLookupResult::NotFound(s) => MatchResult::NotFound(s),
            AccountLookupResult::Ambiguous(s, hits) => MatchResult::Ambiguous(s, hits),
        },
    }
}

fn build_user_message_terminate_json(message: &str) -> String {
    serde_json::json!({
        "injectSteps": [
            {
                "errorMessage": {
                    "userMessage": message
                }
            }
        ],
        "terminationBehavior": "terminate"
    })
    .to_string()
}

/// 脱离 Antigravity 宿主进程树拉起 `AgyKit.exe --switch-account <id>`（强制全 Stdio::null()，杜绝 EPIPE 管道继承）
fn spawn_detached_switch_process(account_id: &str, conv_id: Option<&str>) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("无法获取 AgyKit 可执行文件路径: {}", e))?;

    let mut args = vec![SWITCH_ACCOUNT_ARG.to_string(), account_id.to_string()];
    if let Some(cid) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.push(RESUME_CONV_ARG.to_string());
        args.push(cid.to_string());
    }

    let spawn_with = |flags: u32| {
        let mut cmd = Command::new(&exe);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(flags);
        cmd.spawn()
    };

    #[cfg(target_os = "windows")]
    {
        if spawn_with(
            DETACHED_PROCESS
                | CREATE_NEW_PROCESS_GROUP
                | CREATE_BREAKAWAY_FROM_JOB
                | CREATE_NO_WINDOW,
        )
        .is_ok()
        {
            return Ok(());
        }
        spawn_with(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .map_err(|e| format!("拉起 AgyKit 切号进程失败: {}", e))?;
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        spawn_with(0).map_err(|e| format!("拉起 AgyKit 切号进程失败: {}", e))?;
        Ok(())
    }
}

fn handle_pre_invocation_payload(
    raw_stdin: &str,
    accounts: &[Account],
    current_id: Option<&str>,
    dispatch_switch: impl FnOnce(&str, Option<&str>) -> Result<(), String>,
) -> String {
    let Ok(input) = serde_json::from_str::<PreInvocationInput>(raw_stdin) else {
        return "{}".to_string();
    };
    if input.invocation_num != 0 {
        return "{}".to_string();
    }
    let Some(cmd) = parse_account_command(&input.last_user_input) else {
        return "{}".to_string();
    };
    let conv_id = {
        let c = input.conversation_id.trim();
        (!c.is_empty()).then_some(c)
    };

    if cmd == AccountCommand::List {
        let text = format_accounts_plain(accounts, current_id);
        return build_user_message_terminate_json(&text);
    }

    if cmd == AccountCommand::Status {
        let text = crate::modules::antigravity_capsule::collect_four_part_status(false);
        return build_user_message_terminate_json(&text);
    }

    match match_switch_target(accounts, &cmd) {
        MatchResult::Matched(target) => {
            if current_id.is_some_and(|cid| cid == target.id) {
                let text = format!("当前已在使用 {}，无需重启切换。", target.email);
                return build_user_message_terminate_json(&text);
            }
            if target.pending_oauth {
                let text = format!(
                    "账号 {} 尚未完成登录捕获，无法切换。请先在 AgyKit 主窗口完成官方客户端登录或导入凭据。",
                    target.email
                );
                return build_user_message_terminate_json(&text);
            }
            if target.disabled {
                let text = format!(
                    "账号 {} 当前处于异常/禁用状态，无法切换。请先在 AgyKit 主窗口重新登录恢复。",
                    target.email
                );
                return build_user_message_terminate_json(&text);
            }
            if !target.enabled {
                let text = format!(
                    "账号 {} 当前未启用，请先在 AgyKit 主面板开启启用圆点后再切换。",
                    target.email
                );
                return build_user_message_terminate_json(&text);
            }
            match dispatch_switch(&target.id, conv_id) {
                Ok(()) => {
                    let text = format!(
                        "正在重启 Antigravity 并切换至 {}…（若正在使用 Remote Control，重启后请在网页端同步切换为对应 Google 账号即可重连）",
                        target.email
                    );
                    build_user_message_terminate_json(&text)
                }
                Err(err) => {
                    let text = format!("触发切换至 {} 失败：{}", target.email, err);
                    build_user_message_terminate_json(&text)
                }
            }
        }
        MatchResult::NoAccounts => build_user_message_terminate_json(
            "暂无已保存的 Antigravity 账号，请先在 AgyKit 主窗口中添加账号。",
        ),
        MatchResult::OutOfRange { index, total } => {
            let text = format!(
                "序号 {} 超出范围（有效范围 1..={}）。{}",
                index,
                total,
                format_accounts_plain(accounts, current_id)
            );
            build_user_message_terminate_json(&text)
        }
        MatchResult::NotFound(kw) => {
            let text = format!(
                "未找到匹配 {} 的账号。{}",
                kw,
                format_accounts_plain(accounts, current_id)
            );
            build_user_message_terminate_json(&text)
        }
        MatchResult::Ambiguous(kw, hits) => {
            let items: Vec<String> = hits
                .into_iter()
                .map(|(idx, acc)| format!("【{}】{}", idx + 1, acc.email))
                .collect();
            let text = format!(
                "关键词 {} 匹配到多个账号，请改用 /acc 序号 精确切换：{}。",
                kw,
                items.join("；")
            );
            build_user_message_terminate_json(&text)
        }
    }
}

/// `--hook-account` 命令行极速入口（不初始化 GUI/托盘/单实例，跑完即退）
pub fn run_hook_account_cli() -> i32 {
    let mut raw_stdin = String::new();
    let _ = io::stdin().read_to_string(&mut raw_stdin);

    let output = match serde_json::from_str::<PreInvocationInput>(&raw_stdin) {
        Ok(input) if input.invocation_num == 0 => match parse_account_command(&input.last_user_input) {
            Some(AccountCommand::Status) => {
                let text = crate::modules::antigravity_capsule::collect_four_part_status(false);
                build_user_message_terminate_json(&text)
            }
            Some(_) => match crate::modules::list_accounts() {
                Ok(accounts) => {
                    let current_id = crate::modules::get_current_account_id().ok().flatten();
                    handle_pre_invocation_payload(
                        &raw_stdin,
                        &accounts,
                        current_id.as_deref(),
                        spawn_detached_switch_process,
                    )
                }
                Err(err) => build_user_message_terminate_json(&format!(
                    "读取 AgyKit 本地账号库失败，请打开主窗口检查数据状态：{}",
                    err
                )),
            },
            None => "{}".to_string(),
        },
        _ => "{}".to_string(),
    };

    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(output.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
    0
}

fn build_hook_wrapper_script(exe_path: &str) -> String {
    let escaped = exe_path.replace('%', "%%");
    format!("@echo off\r\n\"{}\" {}\r\n", escaped, HOOK_ACCOUNT_ARG)
}

fn build_hook_command_string(wrapper_path: &str) -> String {
    format!("\"{}\"", wrapper_path)
}

fn build_hook_entry_value(wrapper_path: &str) -> serde_json::Value {
    serde_json::json!({
        "PreInvocation": [
            {
                "type": "command",
                "command": build_hook_command_string(wrapper_path),
                "timeout": 10
            }
        ]
    })
}

/// 增量合并或摘除 `hooks.json` 中的 `agykit-account` 项，保留用户其他 Hook；
/// 原文件解析失败或根节点非 Object 时返回 Err 熔断，绝不覆盖原文件。
/// 返回 `Ok(None)` 表示内容无需变更。
fn update_hooks_json_content(
    existing: Option<&str>,
    wrapper_path: Option<&str>,
) -> Result<Option<String>, String> {
    let mut root_map = match existing.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if wrapper_path.is_none() {
                return Ok(None);
            }
            serde_json::Map::new()
        }
        Some(raw) => {
            let parsed: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| format!("解析现有 hooks.json 失败，已熔断不覆盖: {}", e))?;
            match parsed {
                serde_json::Value::Object(map) => map,
                _ => {
                    return Err(
                        "现有 hooks.json 根节点不是 JSON 对象，已熔断不覆盖".to_string()
                    );
                }
            }
        }
    };

    match wrapper_path {
        Some(path) => {
            let desired_entry = build_hook_entry_value(path);
            if root_map.get(HOOK_KEY) == Some(&desired_entry) {
                return Ok(None);
            }
            root_map.insert(HOOK_KEY.to_string(), desired_entry);
        }
        None => {
            if root_map.remove(HOOK_KEY).is_none() {
                return Ok(None);
            }
        }
    }

    let formatted = serde_json::to_string_pretty(&serde_json::Value::Object(root_map))
        .map_err(|e| format!("序列化 hooks.json 失败: {}", e))?;
    Ok(Some(formatted))
}

fn gemini_config_dir() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "无法获取用户主目录".to_string())?;
    Ok(home.join(".gemini").join("config"))
}

/// 主动清理历史遗留的 `~/.gemini/config/skills/{account,acc}/SKILL.md`（杜绝向云端系统提示泄露工具痕迹）
fn cleanup_legacy_account_skill_file(config_dir: &std::path::Path) {
    for legacy_name in ["account", "acc"] {
        let skill_dir = config_dir.join("skills").join(legacy_name);
        let skill_path = skill_dir.join("SKILL.md");
        if skill_path.exists() {
            match crate::modules::atomic_write::remove_file_locked(&skill_path) {
                Ok(true) => {
                    crate::modules::logger::log_info(&format!(
                        "[AgyCommand] 已清理历史遗留 /{} SKILL.md（改用纯 PreInvocation Hook 防提示词泄露）: {}",
                        legacy_name,
                        skill_path.display()
                    ));
                }
                Ok(false) => {}
                Err(err) => {
                    crate::modules::logger::log_warn(&format!(
                        "[AgyCommand] 清理遗留 /{} SKILL.md 失败: {}",
                        legacy_name, err
                    ));
                }
            }
            let bak_path = skill_dir.join("SKILL.md.bak");
            let _ = std::fs::remove_file(&bak_path);
            let _ = std::fs::remove_dir(&skill_dir);
        }
    }
}

/// 幂等同步全局纯 `PreInvocation` Hook（始终清理旧 `SKILL.md`；`enabled=false` 时摘除 `hooks.json` 对应项与转发脚本）
pub fn sync_global_account_command_files(enabled: bool) -> Result<(), String> {
    let config_dir = gemini_config_dir()?;

    // 1. 无论开关如何，始终确保删除历史遗留的 SKILL.md，保证零云端系统提示词泄露
    cleanup_legacy_account_skill_file(&config_dir);

    let wrapper_path = config_dir.join(HOOK_WRAPPER_FILE);
    let hooks_path = config_dir.join("hooks.json");
    let existing_hooks = match std::fs::read_to_string(&hooks_path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("读取 hooks.json 失败: {}", err)),
    };

    if !enabled {
        if let Some(updated_json) = update_hooks_json_content(existing_hooks.as_deref(), None)? {
            crate::modules::atomic_write::write_string_atomic(&hooks_path, &updated_json)
                .map_err(|e| format!("更新 hooks.json 摘除 /account Hook 失败: {}", e))?;
            crate::modules::logger::log_info("[AgyCommand] 已从 hooks.json 摘除 agykit-account 项");
        }
        if wrapper_path.exists() {
            let _ = crate::modules::atomic_write::remove_file_locked(&wrapper_path);
        }
        return Ok(());
    }

    let exe = std::env::current_exe()
        .map_err(|e| format!("无法获取当前 AgyKit 可执行文件路径: {}", e))?;
    let exe_str = exe.to_string_lossy().to_string();

    // 2. 同步固定路径转发脚本 `~/.gemini/config/agykit-hook.cmd`
    let wrapper_str = wrapper_path.to_string_lossy().to_string();
    let desired_wrapper = build_hook_wrapper_script(&exe_str);
    let wrapper_matches = std::fs::read_to_string(&wrapper_path)
        .map(|s| s == desired_wrapper)
        .unwrap_or(false);
    if !wrapper_matches {
        crate::modules::atomic_write::write_string_atomic(&wrapper_path, &desired_wrapper)
            .map_err(|e| format!("写入 agykit-hook.cmd 失败: {}", e))?;
        crate::modules::logger::log_info(&format!(
            "[AgyCommand] 已同步固定 Hook 转发脚本: {} -> {}",
            wrapper_path.display(),
            exe_str
        ));
    }

    // 3. 增量合并 `~/.gemini/config/hooks.json`
    if let Some(updated_json) =
        update_hooks_json_content(existing_hooks.as_deref(), Some(&wrapper_str))?
    {
        crate::modules::atomic_write::write_string_atomic(&hooks_path, &updated_json)
            .map_err(|e| format!("写入 hooks.json 失败: {}", e))?;
        crate::modules::logger::log_info(&format!(
            "[AgyCommand] 已同步全局 hooks.json ({}): {}",
            HOOK_KEY,
            hooks_path.display()
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{QuotaData, TokenData};
    use std::cell::RefCell;

    fn make_acc(
        id: &str,
        email: &str,
        notes: Option<&str>,
        g_pct: i32,
        c_pct: i32,
    ) -> Account {
        let token = TokenData::new(
            "a".to_string(),
            "r".to_string(),
            3600,
            Some(email.to_string()),
            None,
            None,
        );
        let mut acc = Account::new(id.to_string(), email.to_string(), token);
        acc.notes = notes.map(str::to_string);
        let mut q = QuotaData::new();
        q.add_model("gemini-5h".to_string(), None, g_pct, String::new());
        q.add_model("claude:5h".to_string(), None, c_pct, String::new());
        acc.quota = Some(q);
        acc
    }

    #[test]
    fn parse_account_command_handles_variants_and_ignores_others() {
        assert_eq!(parse_account_command("/acc"), Some(AccountCommand::List));
        assert_eq!(
            parse_account_command("  /ACC  "),
            Some(AccountCommand::List)
        );
        assert_eq!(
            parse_account_command("<USER_REQUEST>\n/acc list\n</USER_REQUEST>"),
            Some(AccountCommand::List)
        );
        assert_eq!(
            parse_account_command("/acc 2"),
            Some(AccountCommand::SwitchTarget("2".to_string()))
        );
        assert_eq!(
            parse_account_command("/acc alice@gmail.com"),
            Some(AccountCommand::SwitchTarget("alice@gmail.com".to_string()))
        );
        assert_eq!(parse_account_command("/account"), None);
        assert_eq!(parse_account_command("/accept"), None);
        assert_eq!(parse_account_command("/access"), None);
        assert_eq!(parse_account_command("/status"), Some(AccountCommand::Status));
        assert_eq!(parse_account_command("  /STATUS  "), Some(AccountCommand::Status));
        assert_eq!(parse_account_command("/statue"), Some(AccountCommand::Status));
        assert_eq!(
            parse_account_command("<USER_REQUEST>\n/statue\n</USER_REQUEST>"),
            Some(AccountCommand::Status)
        );
        assert_eq!(parse_account_command("/statues"), None);
        assert_eq!(parse_account_command("/status extra"), None);
        assert_eq!(parse_account_command("请帮我看看 /acc 怎么用"), None);
        assert_eq!(parse_account_command("/plan 重构代码"), None);
    }

    #[test]
    fn format_four_part_status_covers_all_required_states() {
        use crate::modules::antigravity_capsule::format_four_part_status;

        assert_eq!(
            format_four_part_status(true, true, true, false, Some("demo@gmail.com")),
            "AgyKit状态：运行中\n本地面板：已连接\nAntigravity状态：运行中\n当前账号：demo@gmail.com"
        );
        assert_eq!(
            format_four_part_status(true, true, true, true, Some("demo@gmail.com")),
            "AgyKit状态：运行中\n本地面板：已连接\nAntigravity状态：待更新\n当前账号：demo@gmail.com"
        );
        assert_eq!(
            format_four_part_status(false, true, true, true, Some("demo@gmail.com")),
            "AgyKit状态：未运行\n本地面板：未连接\nAntigravity状态：运行中\n当前账号：demo@gmail.com"
        );
        assert_eq!(
            format_four_part_status(true, false, false, false, None),
            "AgyKit状态：运行中\n本地面板：未连接\nAntigravity状态：未运行\n当前账号：未选择"
        );
    }

    #[test]
    fn handle_pre_invocation_blocks_disabled_account_and_displays_three_states() {
        let mut disabled_acc = make_acc("a2", "bob@gmail.com", None, 90, 90);
        disabled_acc.disabled = true;
        let mut paused_acc = make_acc("a3", "carol@gmail.com", None, 100, 100);
        paused_acc.enabled = false;
        let accounts = vec![
            make_acc("a1", "alice@gmail.com", None, 50, 50),
            disabled_acc,
            paused_acc,
        ];
        let called = RefCell::new(false);

        let out = handle_pre_invocation_payload(
            r#"{"invocationNum":0,"lastUserInput":"/acc 2"}"#,
            &accounts,
            Some("a1"),
            |_, _| {
                *called.borrow_mut() = true;
                Ok(())
            },
        );
        assert!(!*called.borrow());
        assert!(out.contains("异常/禁用状态"));

        let paused_out = handle_pre_invocation_payload(
            r#"{"invocationNum":0,"lastUserInput":"/acc 3"}"#,
            &accounts,
            Some("a1"),
            |_, _| {
                *called.borrow_mut() = true;
                Ok(())
            },
        );
        assert!(!*called.borrow());
        assert!(paused_out.contains("未启用"));

        let list_out = handle_pre_invocation_payload(
            r#"{"invocationNum":0,"lastUserInput":"/acc"}"#,
            &accounts,
            Some("a1"),
            |_, _| Ok(()),
        );
        assert!(list_out.contains("活跃中"));
        assert!(list_out.contains("异常"));
        assert!(list_out.contains("休眠中·未启用"));
        assert!(list_out.contains("/acc"));
    }

    #[test]
    fn update_hooks_json_supports_merge_idempotent_remove_and_guards_invalid_json() {
        let existing = r#"{
  "other-hook": {
    "PostToolUse": []
  }
}"#;
        let wrapper = r"C:\Users\Demo\.gemini\config\agykit-hook.cmd";
        let merged = update_hooks_json_content(Some(existing), Some(wrapper))
            .unwrap()
            .expect("should update");
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert!(parsed.get("other-hook").is_some());
        assert_eq!(
            parsed["agykit-account"]["PreInvocation"][0]["command"],
            "\"C:\\Users\\Demo\\.gemini\\config\\agykit-hook.cmd\""
        );
        assert!(build_hook_wrapper_script(r"C:\100%\AgyKit.exe")
            .contains("\"C:\\100%%\\AgyKit.exe\" --hook-account"));

        // 幂等
        assert!(update_hooks_json_content(Some(&merged), Some(wrapper))
            .unwrap()
            .is_none());

        // 摘除：保留 other-hook，删除 agykit-account
        let removed = update_hooks_json_content(Some(&merged), None)
            .unwrap()
            .expect("should remove");
        let parsed_removed: serde_json::Value = serde_json::from_str(&removed).unwrap();
        assert!(parsed_removed.get("other-hook").is_some());
        assert!(parsed_removed.get("agykit-account").is_none());
        assert!(update_hooks_json_content(Some(&removed), None)
            .unwrap()
            .is_none());

        // 熔断
        assert!(update_hooks_json_content(Some("{bad json"), Some(wrapper)).is_err());
        assert!(update_hooks_json_content(Some("[1,2,3]"), None).is_err());
    }
}
