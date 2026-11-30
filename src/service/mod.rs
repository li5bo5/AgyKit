//! AgyKit 统一异步业务服务层（纯 Rust，零 GUI 框架耦合）

use crate::error::{AppError, AppResult};
use crate::events::{self, AppEvent};
use crate::models;
use crate::modules;
use crate::modules::antigravity_capsule::{self, CapsuleRuntimeStatus};
use crate::modules::config::{self, UserConfig};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

static GLOBAL_RUNTIME: OnceLock<Runtime> = OnceLock::new();
static NATIVE_LOGIN_CANCEL: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

/// 切号触发来源（用于全场景日志与 Telegram 切号结果通知）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchTriggerSource {
    MainUi,
    Capsule,
    Hook,
    Telegram,
    AutoRotate,
}

impl SwitchTriggerSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::MainUi => "主窗口手动",
            Self::Capsule => "底栏胶囊",
            Self::Hook => "本地 /acc",
            Self::Telegram => "Telegram 远程",
            Self::AutoRotate => "余额归零自动",
        }
    }
}

/// 单点冷账号刷新返回状态
#[derive(Debug, Clone)]
pub enum SingleRefreshOutcome {
    Updated(Box<models::Account>),
    Skipped(String),
}

/// 获取全局共享的 Tokio 多线程运行时
pub fn runtime() -> &'static Runtime {
    GLOBAL_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("agykit-bg")
            .build()
            .expect("初始化 Tokio 后台运行时失败")
    })
}

/// 在全局运行时上派生异步任务
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(future)
}

fn legacy_antigravity_state_db_path() -> Result<PathBuf, String> {
    let path = modules::antigravity_paths::legacy_state_db_path()?;
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(conn) = rusqlite::Connection::open(&path) {
            let _ = conn.execute(
                "CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value TEXT)",
                [],
            );
        }
    }
    Ok(path)
}

/// 切号拉起客户端后执行 10~20s 轮询健康检查：确认进程存活且当前身份已切换为目标账号
async fn verify_antigravity_post_launch_health(
    target_email: &str,
    expected_refresh_token: &str,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let min_check_window = Instant::now() + Duration::from_secs(4);
    let mut ls_verified = false;
    let mut alive_seen = false;

    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;

        let alive = tokio::task::spawn_blocking(modules::process::is_antigravity_running)
            .await
            .unwrap_or(false);
        if !alive {
            if Instant::now() >= min_check_window {
                return Err("Antigravity 启动后进程未保持存活（可能异常退出）".to_string());
            }
            continue;
        }
        alive_seen = true;

        // 优先确认官方客户端内存 LanguageServer 已核验对齐目标邮箱
        if antigravity_capsule::get_verified_ls_email_public()
            .is_some_and(|e| e.eq_ignore_ascii_case(target_email))
        {
            ls_verified = true;
            break;
        }

        // 若经过 10 秒客户端进程稳定存活且系统凭据与 state.vscdb 身份一致，也可放行（兼容客户端停在无对话首页未立即连上 LS 的场景）
        if Instant::now() >= deadline - Duration::from_secs(10) {
            let target_email_owned = target_email.to_string();
            let expected_rt = expected_refresh_token.trim().to_string();
            let local_aligned = tokio::task::spawn_blocking(move || {
                let cred_ok =
                    modules::antigravity_credential::read_antigravity_system_credential()
                        .ok()
                        .flatten()
                        .is_some_and(|c| c.refresh_token.trim() == expected_rt);
                let db_ok = legacy_antigravity_state_db_path()
                    .ok()
                    .and_then(|p| modules::db::read_state_db_user_email(&p))
                    .is_some_and(|e| e.eq_ignore_ascii_case(&target_email_owned));
                cred_ok && db_ok
            })
            .await
            .unwrap_or(false);
            if local_aligned && Instant::now() >= deadline - Duration::from_secs(6) {
                return Ok("进程存活且本地凭据身份已对齐".to_string());
            }
        }
    }

    if ls_verified {
        Ok("进程存活且客户端会话身份已核验对齐".to_string())
    } else if alive_seen {
        Ok("进程已启动存活（会话面板加载中）".to_string())
    } else {
        Err("等待 Antigravity 启动健康检查超时（20s 内未检测到主进程存活）".to_string())
    }
}

fn format_switch_failure_tg_msg(
    source: SwitchTriggerSource,
    target_email: &str,
    err: &str,
) -> String {
    let tail = modules::logger::read_recent_log_lines(12)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("\n\n最近诊断日志：\n{}", s))
        .unwrap_or_default();
    format!(
        "❌ 切号失败（{}）\n目标账号：{}\n失败原因：{}{}",
        source.label(),
        target_email,
        err,
        tail
    )
}

/// 统一重启切号核心逻辑（主界面 / 底栏胶囊 / 本地 `/account` / Telegram / 余额归零自动切号共用）
pub async fn perform_switch_account_internal(
    account_id: String,
    resume_conv_hint: Option<String>,
    trigger_source: SwitchTriggerSource,
) -> Result<models::Account, String> {
    let switch_t0 = Instant::now();
    let _permit =
        modules::account::try_begin_antigravity_switch(&modules::account::ANTIGRAVITY_SWITCH_GATE)
            .map_err(|_| "正在切换账号或原生登录中，请稍候...".to_string())?;
    antigravity_capsule::wake_capsule_now();

    let account = match modules::account::prepare_account_for_injection(&account_id).await {
        Ok(acc) => acc,
        Err(err) => {
            modules::telegram::notify_if_enabled(format_switch_failure_tg_msg(
                trigger_source,
                &account_id,
                &err,
            ));
            return Err(err);
        }
    };
    let prep_ms = switch_t0.elapsed().as_millis();
    let is_running = tokio::task::spawn_blocking(modules::process::is_antigravity_running)
        .await
        .unwrap_or(false);
    let enable_cdp = config::should_maintain_cdp_bridge(&config::get_user_config());

    modules::logger::log_info(&format!(
        "[Switch] 开始重启切换账号: source={}, target={}, prep_ms={}, client_running={}, cdp={}",
        trigger_source.label(),
        account.email,
        prep_ms,
        is_running,
        enable_cdp
    ));

    let short_name = account
        .email
        .split('@')
        .next()
        .unwrap_or(&account.email)
        .to_string();

    if is_running {
        // 切出热账号前主动抓取最后一次面板快照，确保最新剩余额度与预计重置时间落盘
        antigravity_capsule::flush_current_hot_account_quota_before_switch().await;
        antigravity_capsule::prepare_switch_resume_before_close(
            resume_conv_hint.as_deref(),
            &account.email,
        )
        .await;
        antigravity_capsule::publish_switch_notice(
            true,
            format!("正在重启切换至 {}...", short_name),
        );
        if let Err(err) = tokio::task::spawn_blocking(move || {
            if enable_cdp {
                let _ = modules::process::sync_antigravity_shortcuts_cdp(true);
            }
            modules::process::close_antigravity(10)
        })
        .await
        .map_err(|e| format!("关闭 Antigravity 任务失败: {}", e))
        .and_then(|inner| inner)
        {
            antigravity_capsule::clear_pending_switch_resume();
            antigravity_capsule::publish_switch_notice(false, "✕ 关闭客户端失败，已中止切号");
            modules::telegram::notify_if_enabled(format_switch_failure_tg_msg(
                trigger_source,
                &account.email,
                &err,
            ));
            return Err(err);
        }
    }

    let account_for_cred = account.clone();
    let write_res = tokio::task::spawn_blocking(move || {
        let cred_backup = modules::antigravity_credential::capture_desktop_credential_snapshot().ok();
        let db_path = legacy_antigravity_state_db_path().ok();
        let db_backup = db_path
            .as_deref()
            .and_then(|p| modules::db::capture_state_db_auth_snapshot(p).ok());
        let app_storage_path = modules::antigravity_paths::app_storage_json_path().ok();
        let app_storage_backup = app_storage_path
            .as_deref()
            .and_then(|p| modules::db::capture_app_storage_onboarding_snapshot(p).ok());

        modules::antigravity_credential::write_antigravity_desktop_switch_credentials(
            &account_for_cred,
        )?;
        if let Some(ref p) = db_path {
            if let Err(db_err) = modules::db::inject_account_token_to_path(p, &account_for_cred) {
                if let Some(ref snap) = cred_backup {
                    let _ = modules::antigravity_credential::restore_desktop_credential_snapshot(snap);
                }
                if let Some(ref db_snap) = db_backup {
                    let _ = modules::db::restore_state_db_auth_snapshot(p, db_snap);
                }
                if let (Some(ref storage_path), Some(ref storage_snap)) =
                    (&app_storage_path, &app_storage_backup)
                {
                    let _ = modules::db::restore_app_storage_onboarding_snapshot(
                        storage_path,
                        storage_snap,
                    );
                }
                return Err(db_err);
            }
        }
        if let Some(ref storage_path) = app_storage_path {
            if let Err(storage_err) =
                modules::db::sync_app_storage_onboarding_to_path(storage_path, &account_for_cred)
            {
                modules::logger::log_warn(&format!(
                    "[Switch] 同步 app_storage.json 引导态失败（不阻断切号）: {}",
                    storage_err
                ));
            }
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("写入账号凭据任务失败: {}", e))
    .and_then(|inner| inner);

    if let Err(write_err) = write_res {
        antigravity_capsule::clear_pending_switch_resume();
        if is_running {
            modules::logger::log_warn(&format!(
                "[Switch] 写入新账号凭据失败 ({})，尝试重新拉起 Antigravity 恢复现场",
                write_err
            ));
            let _ = tokio::task::spawn_blocking(move || {
                modules::process::launch_antigravity(enable_cdp)
            })
            .await;
        }
        modules::telegram::notify_if_enabled(format_switch_failure_tg_msg(
            trigger_source,
            &account.email,
            &write_err,
        ));
        return Err(write_err);
    }

    let commit_id = account.id.clone();
    let committed = tokio::task::spawn_blocking(move || {
        modules::account::commit_switched_account(&commit_id)
    })
    .await
    .map_err(|e| format!("提交切号状态任务失败: {}", e))??;

    antigravity_capsule::invalidate_ls_quota_cache();
    if is_running {
        antigravity_capsule::activate_pending_switch_resume();
    }

    let launch_res = tokio::task::spawn_blocking(move || {
        modules::process::launch_antigravity(enable_cdp)
    })
    .await
    .map_err(|e| format!("启动 Antigravity 任务失败: {}", e))
    .and_then(|inner| inner);

    if let Err(err) = launch_res {
        antigravity_capsule::clear_pending_switch_resume();
        modules::logger::log_error(&format!(
            "[Switch] 账号凭据已切换，但自动启动 Antigravity 失败: {}",
            err
        ));
        modules::telegram::notify_if_enabled(format_switch_failure_tg_msg(
            trigger_source,
            &committed.email,
            &format!("凭据已切换但启动客户端失败：{}", err),
        ));
        return Err(format!("账号凭据已写入，但启动 Antigravity 失败：{}", err));
    }

    // 统一执行 10~20s 启动健康检查后再判定切号完成并发送 Telegram 通知
    let health_res =
        verify_antigravity_post_launch_health(&committed.email, &committed.token.refresh_token)
            .await;

    let elapsed_secs = switch_t0.elapsed().as_secs_f64();
    match health_res {
        Ok(health_note) => {
            if trigger_source != SwitchTriggerSource::AutoRotate {
                antigravity_capsule::reset_auto_rotate_circuit_breaker();
            }
            modules::logger::log_info(&format!(
                "[Switch] 重启切号完成: source={}, target={}, total_s={:.1}, health={}",
                trigger_source.label(),
                committed.email,
                elapsed_secs,
                health_note
            ));
            modules::telegram::notify_if_enabled(format!(
                "✅ 切号成功（{}）\n当前账号：{}\n健康检查：{}\n耗时：{:.1}s",
                trigger_source.label(),
                committed.email,
                health_note,
                elapsed_secs
            ));
            Ok(committed)
        }
        Err(health_err) => {
            modules::logger::log_warn(&format!(
                "[Switch] 启动健康检查未通过: target={}, err={}",
                committed.email, health_err
            ));
            modules::telegram::notify_if_enabled(format_switch_failure_tg_msg(
                trigger_source,
                &committed.email,
                &health_err,
            ));
            Err(health_err)
        }
    }
}

pub async fn switch_account(account_id: String) -> Result<models::Account, String> {
    let switched =
        perform_switch_account_internal(account_id, None, SwitchTriggerSource::MainUi).await?;
    events::emit(AppEvent::AccountsChanged);
    Ok(switched)
}

pub fn spawn_delayed_cli_account_switch(account_id: String, resume_conv_hint: Option<String>) {
    spawn(async move {
        // 留出窗口让 Antigravity 将 Hook 的回显写入对话框并渲染完成
        tokio::time::sleep(Duration::from_millis(1500)).await;
        modules::logger::log_info(&format!(
            "[AgyCommand] 收到命令行切号指令，开始执行统一重启切号: account_id={}, conv={:?}",
            account_id, resume_conv_hint
        ));
        match perform_switch_account_internal(
            account_id,
            resume_conv_hint,
            SwitchTriggerSource::Hook,
        )
        .await
        {
            Ok(acc) => {
                modules::logger::log_info(&format!("[AgyCommand] 命令行切号完成: {}", acc.email));
                events::emit(AppEvent::AccountsChanged);
            }
            Err(err) => {
                modules::logger::log_warn(&format!("[AgyCommand] 命令行切号失败: {}", err));
            }
        }
    });
}

pub fn list_accounts_sync() -> Result<Vec<models::Account>, String> {
    modules::list_accounts()
}

pub fn get_current_account_sync() -> Result<Option<models::Account>, String> {
    modules::get_current_account()
}

/// 统一处理单/多行 Refresh Token、完整/简化 JSON 与 2~5 段 `----` 分隔文本导入
pub async fn import_accounts_from_text(raw: String) -> Result<usize, String> {
    let imported = import_from_json(raw).await?;
    if imported.is_empty() {
        return Err("未能成功导入任何账号，请检查内容格式或 Token 是否有效".to_string());
    }
    Ok(imported.len())
}

pub async fn delete_account(account_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || modules::delete_account(&account_id))
        .await
        .map_err(|e| format!("删除账号任务失败: {}", e))??;
    events::emit(AppEvent::AccountsChanged);
    Ok(())
}

pub async fn reorder_accounts(account_ids: Vec<String>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || modules::reorder_accounts(&account_ids))
        .await
        .map_err(|e| format!("保存账号排序任务失败: {}", e))??;
    events::emit(AppEvent::AccountsChanged);
    Ok(())
}

pub async fn update_account_label(
    account_id: String,
    custom_label: Option<String>,
) -> Result<models::Account, String> {
    let updated = tokio::task::spawn_blocking(move || {
        modules::account::update_account_preferences(&account_id, custom_label)
    })
    .await
    .map_err(|e| format!("更新账号标签任务失败: {}", e))??;
    events::emit(AppEvent::AccountsChanged);
    Ok(updated)
}

pub async fn set_account_enabled(
    account_id: String,
    enabled: bool,
) -> Result<models::Account, String> {
    let updated = tokio::task::spawn_blocking(move || {
        modules::account::set_account_enabled(&account_id, enabled)
    })
    .await
    .map_err(|e| format!("更新账号启用状态任务失败: {}", e))??;
    antigravity_capsule::wake_capsule_now();
    events::emit(AppEvent::AccountsChanged);
    Ok(updated)
}

/// 单点冷账号显式刷新（严格串行 + 3 分钟冷却 + 5h/Week 满额/已重置跳过 + 429/401 熔断告警）
pub async fn refresh_single_cold_account(account_id: String) -> AppResult<SingleRefreshOutcome> {
    let current_id = tokio::task::spawn_blocking(modules::get_current_account_id)
        .await
        .ok()
        .and_then(|r| r.ok())
        .flatten();

    if current_id.as_deref() == Some(account_id.as_str()) {
        antigravity_capsule::invalidate_ls_quota_cache();
        return Ok(SingleRefreshOutcome::Skipped(
            "当前活跃热账号跟随官方客户端本地面板实时同步，无需手动查询云端".to_string(),
        ));
    }

    if let Err(breaker_msg) = modules::quota::check_global_rate_limit_breaker() {
        return Err(AppError::Account(breaker_msg));
    }

    if let Err(remain_secs) = modules::quota::check_cold_account_cooldown(&account_id) {
        return Ok(SingleRefreshOutcome::Skipped(format!(
            "同一冷账号 3 分钟内仅可手动刷新一次，请 {} 秒后再试",
            remain_secs
        )));
    }

    let id_for_load = account_id.clone();
    let mut account = tokio::task::spawn_blocking(move || modules::load_account(&id_for_load))
        .await
        .map_err(|e| AppError::Account(format!("读取账号失败: {}", e)))?
        .map_err(AppError::Account)?;

    let now_ts = chrono::Utc::now().timestamp();
    if let Some(skip_reason) = modules::quota::should_skip_cold_quota_refresh(&account, now_ts) {
        return Ok(SingleRefreshOutcome::Skipped(skip_reason));
    }

    let _serial_permit = modules::quota::acquire_single_cold_refresh_permit()
        .await
        .map_err(AppError::Account)?;

    if let Err(breaker_msg) = modules::quota::check_global_rate_limit_breaker() {
        return Err(AppError::Account(breaker_msg));
    }

    let quota = match modules::fetch_quota_with_fresh_token(&mut account, true).await {
        Ok(q) => q,
        Err(err) => {
            let err_str = err.to_string();
            if err_str.contains("熔断") || err_str.contains("429") || err_str.contains("401") {
                modules::telegram::notify_if_enabled(format!(
                    "⚠️ 冷账号单点查询触发风控熔断\n账号：{}\n详情：{}",
                    account.email, err_str
                ));
            }
            return Err(err);
        }
    };

    modules::quota::mark_cold_account_refreshed(&account_id);

    let id_for_save = account_id.clone();
    let updated_account = tokio::task::spawn_blocking(move || {
        modules::update_account_quota(&id_for_save, quota)?;
        modules::load_account(&id_for_save)
    })
    .await
    .map_err(|e| AppError::Account(format!("写入配额失败: {}", e)))?
    .map_err(AppError::Account)?;

    events::emit(AppEvent::AccountsChanged);
    Ok(SingleRefreshOutcome::Updated(Box::new(updated_account)))
}

pub async fn launch_antigravity_client() -> Result<u32, String> {
    let enable_cdp = config::should_maintain_cdp_bridge(&config::get_user_config());
    let pid = tokio::task::spawn_blocking(move || modules::process::launch_antigravity(enable_cdp))
        .await
        .map_err(|e| format!("启动客户端任务失败: {}", e))??;
    schedule_capsule_status_probe(Duration::from_millis(1500));
    Ok(pid)
}

/// 持有与切号相同的 `ANTIGRAVITY_SWITCH_GATE` 互斥锁，优雅重启 Antigravity 客户端
pub async fn relaunch_antigravity_with_capsule() -> Result<u32, String> {
    let _permit =
        modules::account::try_begin_antigravity_switch(&modules::account::ANTIGRAVITY_SWITCH_GATE)
            .map_err(|_| "正在切换账号或原生登录中，请稍后再重启客户端".to_string())?;
    let pid = tokio::task::spawn_blocking(|| {
        let _ = modules::process::sync_antigravity_shortcuts_cdp(true);
        modules::process::close_antigravity(10)?;
        modules::process::launch_antigravity(true)
    })
    .await
    .map_err(|e| format!("重开客户端任务失败: {}", e))??;
    schedule_capsule_status_probe(Duration::from_millis(2500));
    Ok(pid)
}

pub fn schedule_capsule_status_probe(delay: Duration) {
    spawn(async move {
        tokio::time::sleep(delay).await;
        if let Ok(status) =
            tokio::task::spawn_blocking(antigravity_capsule::get_runtime_status).await
        {
            events::emit(AppEvent::CapsuleStatusChanged(status));
        }
    });
}

pub async fn import_from_local() -> Result<models::Account, String> {
    let account = modules::import::import_from_local_logic().await?;
    events::emit(AppEvent::AccountsChanged);
    Ok(account)
}

pub async fn import_from_json(json_content: String) -> Result<Vec<models::Account>, String> {
    let accounts = modules::import::import_from_json_logic(json_content).await?;
    if !accounts.is_empty() {
        events::emit(AppEvent::AccountsChanged);
    }
    Ok(accounts)
}

/// 导出完整账号备份 JSON（包含 Refresh Token、标签、备注与配额缓存，返回 `(导出数量, JSON 文本)`）
pub fn export_accounts_json(account_ids: &[String]) -> Result<(usize, String), String> {
    let accounts_to_export = if account_ids.is_empty() {
        modules::list_accounts()?
    } else {
        let mut list = Vec::new();
        for id in account_ids {
            if let Ok(account) = modules::load_account(id) {
                list.push(account);
            }
        }
        list
    };
    let count = accounts_to_export.len();
    let json = serde_json::to_string_pretty(&accounts_to_export)
        .map_err(|e| format!("序列化账号备份失败: {}", e))?;
    Ok((count, json))
}

// ======================= 入口 1：官方客户端原生登录捕获状态机 =======================

struct NativeLoginBackup {
    cred_snapshot: modules::antigravity_credential::DesktopCredentialSnapshot,
    db_path: Option<PathBuf>,
    db_snapshot: Option<modules::db::StateDbAuthSnapshot>,
    previous_current_id: Option<String>,
    was_running: bool,
}

async fn rollback_native_login_backup(backup: NativeLoginBackup) {
    modules::logger::log_info("[NativeLogin] 正在回滚原热账号登录态与客户端现场...");
    let _ = tokio::task::spawn_blocking(move || {
        let _ = modules::process::close_antigravity(8);
        if let Err(err) = modules::antigravity_credential::restore_desktop_credential_snapshot(
            &backup.cred_snapshot,
        ) {
            modules::logger::log_warn(&format!("[NativeLogin] 还原系统凭据失败: {}", err));
        }
        if let (Some(ref p), Some(ref snap)) = (&backup.db_path, &backup.db_snapshot) {
            if let Err(err) = modules::db::restore_state_db_auth_snapshot(p, snap) {
                modules::logger::log_warn(&format!("[NativeLogin] 还原 state.vscdb 失败: {}", err));
            }
        }
        let _ = modules::account::restore_current_account_id(backup.previous_current_id);
        if backup.was_running {
            let _ = modules::process::launch_antigravity(true);
        }
    })
    .await;
    antigravity_capsule::invalidate_ls_quota_cache();
    events::emit(AppEvent::AccountsChanged);
}

pub fn is_native_login_capture_active() -> bool {
    NATIVE_LOGIN_CANCEL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .is_some_and(|g| g.is_some())
}

pub fn cancel_native_login_capture() {
    if let Ok(guard) = NATIVE_LOGIN_CANCEL
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        if let Some(flag) = guard.as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

/// 启动官方桌面客户端原生登录捕获流程（备份原热账号 → 暂清登录态 → 拉起官方端原生登录 → 自动捕获凭据与面板初始额度，取消或未登录关闭则原样回滚）
pub async fn start_native_login_capture() -> Result<models::Account, String> {
    let _permit =
        modules::account::try_begin_antigravity_switch(&modules::account::ANTIGRAVITY_SWITCH_GATE)
            .map_err(|_| "正在切换账号或执行其他原生登录流程，请稍候...".to_string())?;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let mut slot = NATIVE_LOGIN_CANCEL
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| "登录会话状态锁损坏".to_string())?;
        if slot.is_some() {
            return Err("已有原生客户端登录捕获正在进行中".to_string());
        }
        *slot = Some(cancel_flag.clone());
    }
    antigravity_capsule::set_native_login_capture_active(true);

    struct CaptureCleanupGuard;
    impl Drop for CaptureCleanupGuard {
        fn drop(&mut self) {
            antigravity_capsule::set_native_login_capture_active(false);
            if let Ok(mut slot) = NATIVE_LOGIN_CANCEL
                .get_or_init(|| Mutex::new(None))
                .lock()
            {
                *slot = None;
            }
        }
    }
    let _cleanup_guard = CaptureCleanupGuard;

    let was_running = tokio::task::spawn_blocking(modules::process::is_antigravity_running)
        .await
        .unwrap_or(false);
    if was_running {
        // 先抓取原热账号最新余额与重置时间落盘，避免丢失切出前消耗
        antigravity_capsule::flush_current_hot_account_quota_before_switch().await;
    }

    // 1. 备份当前热账号凭据与 state.vscdb，关闭客户端并暂清登录态，再以本地回环 CDP 拉起官方客户端
    let prep_res = tokio::task::spawn_blocking(move || -> Result<NativeLoginBackup, String> {
        let previous_current_id = modules::get_current_account_id().ok().flatten();
        let cred_snapshot =
            modules::antigravity_credential::capture_desktop_credential_snapshot()?;
        let db_path = legacy_antigravity_state_db_path().ok();
        let db_snapshot = db_path
            .as_deref()
            .and_then(|p| modules::db::capture_state_db_auth_snapshot(p).ok());

        if was_running {
            modules::process::close_antigravity(10)?;
        }

        let clear_res = (|| -> Result<(), String> {
            modules::antigravity_credential::clear_antigravity_desktop_credentials()?;
            if let Some(ref p) = db_path {
                modules::db::clear_state_db_auth(p)?;
            }
            modules::process::launch_antigravity(true)?;
            Ok(())
        })();

        let backup = NativeLoginBackup {
            cred_snapshot,
            db_path,
            db_snapshot,
            previous_current_id,
            was_running,
        };

        if let Err(err) = clear_res {
            let _ = modules::antigravity_credential::restore_desktop_credential_snapshot(
                &backup.cred_snapshot,
            );
            if let (Some(ref p), Some(ref snap)) = (&backup.db_path, &backup.db_snapshot) {
                let _ = modules::db::restore_state_db_auth_snapshot(p, snap);
            }
            if backup.was_running {
                let _ = modules::process::launch_antigravity(true);
            }
            return Err(err);
        }

        Ok(backup)
    })
    .await
    .map_err(|e| format!("准备原生客户端登录环境失败: {}", e))??;

    modules::logger::log_info("[NativeLogin] 已暂清登录态并拉起官方 Antigravity，等待用户原生登录...");

    // 2. 每 1 秒轮询 Windows Credential Manager 新凭据（最长 10 分钟）
    let deadline = Instant::now() + Duration::from_secs(600);
    let launched_at = Instant::now();
    let mut missing_proc_ticks = 0u32;
    let captured_refresh_token: String = loop {
        if cancel_flag.load(Ordering::SeqCst) {
            rollback_native_login_backup(prep_res).await;
            return Err("已取消官方客户端登录并恢复原活跃账号".to_string());
        }
        if Instant::now() >= deadline {
            rollback_native_login_backup(prep_res).await;
            return Err("等待官方客户端登录超时（10 分钟），已自动恢复原活跃账号".to_string());
        }

        tokio::time::sleep(Duration::from_secs(1)).await;

        let poll = tokio::task::spawn_blocking(|| {
            let cred = modules::antigravity_credential::read_antigravity_system_credential()
                .ok()
                .flatten();
            let running = modules::process::is_antigravity_running();
            (cred, running)
        })
        .await
        .ok();

        let Some((cred_opt, running)) = poll else {
            continue;
        };

        if let Some(cred) = cred_opt {
            if !cred.refresh_token.trim().is_empty() {
                break cred.refresh_token;
            }
        }

        if launched_at.elapsed() >= Duration::from_secs(5) {
            if !running {
                missing_proc_ticks += 1;
                if missing_proc_ticks >= 2 {
                    rollback_native_login_backup(prep_res).await;
                    return Err("检测到官方客户端在登录完成前已关闭，已自动恢复原活跃账号".to_string());
                }
            } else {
                missing_proc_ticks = 0;
            }
        }
    };

    modules::logger::log_info(
        "[NativeLogin] 已捕获新登录系统凭据，正在读取官方客户端本地面板信息与初始额度...",
    );

    // 3. 最长等待 8 秒，通过本地只读 CDP 面板直接拿到邮箱、显示名与初始 5h/Week 额度及预计重置时间（零额外云端流量）
    let mut live_snap = antigravity_capsule::LocalLiveAccountSnapshot::default();
    let panel_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < panel_deadline {
        if let Some(snap) = antigravity_capsule::probe_local_live_account_snapshot().await {
            if snap.email.is_some() {
                live_snap.email = snap.email;
            }
            if snap.display_name.is_some() {
                live_snap.display_name = snap.display_name;
            }
            if snap.quota.is_some() {
                live_snap.quota = snap.quota;
            }
            if live_snap.email.is_some() && live_snap.quota.is_some() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }

    // 4. 若本地面板未返回邮箱，兜底用 refresh_token 换取 userinfo；落盘并将新号设为当前热账号
    let (email, display_name, token_data) = if let Some(email) = live_snap
        .email
        .clone()
        .filter(|e| e.contains('@'))
    {
        let token = models::TokenData::new(
            String::new(),
            captured_refresh_token.clone(),
            0,
            Some(email.clone()),
            live_snap.quota.as_ref().and_then(|q| q.project_id.clone()),
            None,
        );
        (email, live_snap.display_name.clone(), token)
    } else {
        let token_res = modules::oauth::refresh_access_token(&captured_refresh_token).await?;
        let user_info = modules::oauth::get_user_info(&token_res.access_token).await?;
        let email = user_info.email.clone();
        let token = models::TokenData::new(
            token_res.access_token,
            token_res
                .refresh_token
                .filter(|v| !v.trim().is_empty())
                .unwrap_or(captured_refresh_token),
            token_res.expires_in,
            Some(email.clone()),
            None,
            None,
        )
        .with_oauth_metadata(token_res.oauth_client_key, token_res.id_token);
        (email, user_info.get_display_name(), token)
    };

    let initial_quota = live_snap.quota.clone();
    let email_for_save = email.clone();
    let saved_account = tokio::task::spawn_blocking(move || {
        modules::account::upsert_account_full(
            email_for_save,
            display_name,
            token_data,
            initial_quota,
            None,
            None,
            true,
        )
    })
    .await
    .map_err(|e| format!("保存新登录账号失败: {}", e))??;

    // 5. 若面板尚未返回配额，在登录当下克制单点同步一次初始配额
    let final_account = if saved_account.quota.is_none() {
        let mut acc = saved_account;
        if let Ok(_permit) = modules::quota::acquire_single_cold_refresh_permit().await {
            if let Ok(q) = modules::fetch_quota_with_fresh_token(&mut acc, true).await {
                let id_c = acc.id.clone();
                if let Ok(Ok(reloaded)) = tokio::task::spawn_blocking(move || {
                    modules::update_account_quota(&id_c, q)?;
                    modules::load_account(&id_c)
                })
                .await
                {
                    acc = reloaded;
                }
            }
        }
        acc
    } else {
        saved_account
    };

    antigravity_capsule::invalidate_ls_quota_cache();
    events::emit(AppEvent::AccountsChanged);
    modules::logger::log_info(&format!(
        "[NativeLogin] 官方客户端原生登录捕获成功: {} (has_initial_quota={})",
        final_account.email,
        final_account.quota.is_some()
    ));
    Ok(final_account)
}

// ======================= 设置管理与轻量后台监听 =======================

pub fn get_app_settings() -> UserConfig {
    config::get_user_config()
}

pub fn get_telegram_bot_token_sync() -> String {
    config::get_telegram_bot_token()
}

pub fn get_capsule_status_sync() -> CapsuleRuntimeStatus {
    antigravity_capsule::get_runtime_status()
}

pub async fn save_app_settings(
    settings: UserConfig,
    telegram_bot_token: Option<String>,
) -> Result<UserConfig, String> {
    let prev = config::get_user_config();

    if prev.launch_with_antigravity != settings.launch_with_antigravity {
        let follow = settings.launch_with_antigravity;
        tokio::task::spawn_blocking(move || {
            modules::process::sync_desktop_follow_launch_shortcut(follow, true)
        })
        .await
        .map_err(|e| format!("同步桌面快捷方式任务失败: {}", e))??;
    }

    if let Some(tok) = telegram_bot_token {
        tokio::task::spawn_blocking(move || config::save_telegram_bot_token(&tok))
            .await
            .map_err(|e| format!("加密保存 Telegram Token 任务失败: {}", e))??;
    }

    let settings_to_save = settings.clone();
    let saved = tokio::task::spawn_blocking(move || config::save_user_config(&settings_to_save))
        .await
        .map_err(|e| format!("写入配置文件任务失败: {}", e))??;

    // 仅隐藏/恢复底栏 DOM UI，不移除回环 CDP 参数以保障后台热号同步与自动切号
    if prev.capsule_enabled != saved.capsule_enabled {
        if !saved.capsule_enabled {
            antigravity_capsule::request_dispose();
        } else {
            antigravity_capsule::wake_capsule_now();
        }
    }

    if prev.hook_account_enabled != saved.hook_account_enabled {
        let hook_enabled = saved.hook_account_enabled;
        tokio::task::spawn_blocking(move || {
            modules::agy_command::sync_global_account_command_files(hook_enabled)
        })
        .await
        .map_err(|e| format!("同步 /account Hook 配置任务失败: {}", e))??;
    }

    if prev.auto_switch_mode != saved.auto_switch_mode {
        antigravity_capsule::reset_auto_rotate_circuit_breaker();
    }

    // 同步零驻留 Telegram 控制面状态（关闭立即中止协程并释放内存）
    modules::telegram::sync_telegram_runtime();

    if let Ok(status) = tokio::task::spawn_blocking(antigravity_capsule::get_runtime_status).await {
        events::emit(AppEvent::CapsuleStatusChanged(status));
    }
    Ok(saved)
}

pub async fn test_telegram_notification(
    token: String,
    chat_id: String,
) -> Result<String, String> {
    modules::telegram::send_test_notification(&token, &chat_id).await
}

/// 启动轻量后台运行态监听（零定时云端配额刷新、仅按需探测系统深浅色与同步 Telegram 控制面）
pub fn start_background_schedulers() {
    // 1. 按配置启动或保持休眠 Telegram 控制面（关闭时零协程、零内存）
    modules::telegram::sync_telegram_runtime();

    // 2. 每 2 秒轮询客户端运行态、胶囊连接态及切号/登录忙碌态；仅当 theme == "system" 时探测深浅色注册表
    spawn(async {
        let mut last_capsule: Option<(bool, bool, usize, bool)> = None;
        let mut last_dark = crate::platform::window_state::detect_system_dark_mode();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let watch_system_theme = config::get_user_config().theme == "system";
            let probe = tokio::task::spawn_blocking(move || {
                let status = antigravity_capsule::get_runtime_status();
                let is_dark = if watch_system_theme {
                    Some(crate::platform::window_state::detect_system_dark_mode())
                } else {
                    None
                };
                (status, is_dark)
            })
            .await
            .ok();

            if let Some((status, is_dark_opt)) = probe {
                let busy = modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
                    || is_native_login_capture_active();
                let key = (
                    status.antigravity_running,
                    status.cdp_connected,
                    status.attached_pages,
                    busy,
                );
                if last_capsule != Some(key) {
                    last_capsule = Some(key);
                    events::emit(AppEvent::CapsuleStatusChanged(status));
                }
                if let Some(is_dark) = is_dark_opt {
                    if is_dark != last_dark {
                        last_dark = is_dark;
                        events::emit(AppEvent::SystemThemeChanged);
                    }
                }
            }
        }
    });
}
