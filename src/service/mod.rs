//! AgyKit 统一异步业务服务层（纯本地黑盒状态快照切换，零 Google 云端请求，零 CDP 注入）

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
static LAST_ACCOUNT_SWITCH_AT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

const ACCOUNT_SWITCH_COOLDOWN: Duration = Duration::from_secs(60);

/// 计算全渠道统一切号冷却剩余秒数（`None` 表示当前允许切号）
fn compute_switch_cooldown_remaining_secs(
    last_switch: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> Option<u64> {
    let elapsed = now.saturating_duration_since(last_switch?);
    if elapsed >= cooldown {
        return None;
    }
    let rem = cooldown - elapsed;
    let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
    Some(secs.max(1))
}

/// 查询当前全渠道切号 60 秒冷却剩余秒数（供自动切号、Telegram 与主窗口共用）
pub fn account_switch_cooldown_remaining_secs() -> Option<u64> {
    let guard = LAST_ACCOUNT_SWITCH_AT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()?;
    compute_switch_cooldown_remaining_secs(*guard, Instant::now(), ACCOUNT_SWITCH_COOLDOWN)
}

/// 原子校验并锁定全渠道 60 秒切号冷却窗口（1 分钟内严禁连续切号）
fn try_reserve_account_switch_cooldown() -> Result<(), u64> {
    let lock = LAST_ACCOUNT_SWITCH_AT.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some(rem) = compute_switch_cooldown_remaining_secs(*guard, now, ACCOUNT_SWITCH_COOLDOWN)
    {
        return Err(rem);
    }
    *guard = Some(now);
    Ok(())
}

/// 切号触发来源（用于全场景日志与 Telegram 切号结果通知）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchTriggerSource {
    MainUi,
    Telegram,
    AutoRotate,
}

impl SwitchTriggerSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::MainUi => "主窗口手动",
            Self::Telegram => "Telegram 远程",
            Self::AutoRotate => "余额归零自动",
        }
    }

    /// 本地主窗口手动切号保持静默不推送 TG；仅远程 TG 与自动切号发送通知
    pub fn should_notify_telegram(self) -> bool {
        matches!(self, Self::Telegram | Self::AutoRotate)
    }
}

fn notify_switch_telegram(trigger_source: SwitchTriggerSource, message: String) {
    if trigger_source.should_notify_telegram() {
        modules::telegram::notify_if_enabled(message);
    }
}

/// 获取全局共享的 Tokio 多线程运行时（限定轻量工作线程数，降低多核常驻内存与调度开销）
pub fn runtime() -> &'static Runtime {
    GLOBAL_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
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
                "CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)",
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

        // 优先确认 2B 本机直连 LanguageServer 已核验对齐目标邮箱
        if antigravity_capsule::get_verified_ls_email_public()
            .is_some_and(|e| e.eq_ignore_ascii_case(target_email))
        {
            ls_verified = true;
            break;
        }

        if Instant::now() >= deadline - Duration::from_secs(10) {
            let target_email_owned = target_email.to_string();
            let expected_rt = expected_refresh_token.trim().to_string();
            let local_aligned = tokio::task::spawn_blocking(move || {
                let cred_ok = if expected_rt.is_empty() {
                    modules::antigravity_credential::read_antigravity_system_credential()
                        .ok()
                        .flatten()
                        .is_some()
                } else {
                    modules::antigravity_credential::read_antigravity_system_credential()
                        .ok()
                        .flatten()
                        .is_some_and(|c| c.refresh_token.trim() == expected_rt)
                };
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

fn merge_preserving_existing_db_snapshot(
    mut next: models::ClientAuthSnapshot,
    existing: Option<&models::ClientAuthSnapshot>,
) -> models::ClientAuthSnapshot {
    if let Some(prev) = existing {
        if next.state_db_oauth_token_b64.is_none() {
            next.state_db_oauth_token_b64 = prev.state_db_oauth_token_b64.clone();
        }
        if next.state_db_user_status_b64.is_none() {
            next.state_db_user_status_b64 = prev.state_db_user_status_b64.clone();
        }
        if next.state_db_enterprise_pref_b64.is_none() {
            next.state_db_enterprise_pref_b64 = prev.state_db_enterprise_pref_b64.clone();
        }
    }
    next
}

/// 关闭客户端后，将原活跃热账号当前磁盘上最新的三端本地状态快照回存，保留官方客户端运行期间自动续期的最新凭据
fn save_outgoing_hot_account_snapshot(previous_account_id: Option<&str>) -> Result<(), String> {
    let Some(prev_id) = previous_account_id else {
        return Ok(());
    };
    let prev_acc = modules::load_account(prev_id)?;
    let snap = modules::db::capture_full_client_auth_snapshot()?;
    if !snap.has_desktop_credentials() {
        return Ok(());
    }
    // 核对本地 state.vscdb / app_storage 邮箱与原热账号一致后再回存，严防串号污染
    let db_email = modules::antigravity_paths::legacy_state_db_path()
        .ok()
        .and_then(|p| modules::db::read_state_db_user_email(&p));
    let app_email = modules::antigravity_paths::app_storage_json_path()
        .ok()
        .and_then(|p| modules::db::read_app_storage_last_login_email(&p));
    let email_matches = db_email
        .as_deref()
        .or(app_email.as_deref())
        .is_some_and(|e| e.eq_ignore_ascii_case(&prev_acc.email));
    if email_matches {
        let merged = merge_preserving_existing_db_snapshot(snap, prev_acc.auth_snapshot.as_ref());
        modules::account::update_account_auth_snapshot(prev_id, merged)?;
        modules::logger::log_info(&format!(
            "[Switch] 已回存原热账号最新三端本地快照: {}",
            prev_acc.email
        ));
    }
    Ok(())
}

/// 统一重启切号核心逻辑（纯本地黑盒状态快照切换，零 Google 云端请求，零 CDP 参数）
pub async fn perform_switch_account_internal(
    account_id: String,
    trigger_source: SwitchTriggerSource,
) -> Result<models::Account, String> {
    let switch_t0 = Instant::now();
    if trigger_source != SwitchTriggerSource::AutoRotate {
        antigravity_capsule::abort_pending_auto_rotate_silent();
    }
    let _permit =
        modules::account::try_begin_antigravity_switch(&modules::account::ANTIGRAVITY_SWITCH_GATE)
            .map_err(|_| "正在切换账号或原生登录中，请稍候...".to_string())?;

    if let Some(rem_secs) = account_switch_cooldown_remaining_secs() {
        let msg = format!(
            "切号冷却中（1 分钟内禁止连续切号），请在 {} 秒后再试",
            rem_secs
        );
        modules::logger::log_info(&format!(
            "[Switch] 拦截连续切号: source={}, target_id={}, remaining={}s",
            trigger_source.label(),
            account_id,
            rem_secs
        ));
        if trigger_source == SwitchTriggerSource::Telegram {
            notify_switch_telegram(trigger_source, format!("⏳ {}", msg));
        }
        return Err(msg);
    }

    antigravity_capsule::wake_capsule_now();

    let account = match modules::account::prepare_account_for_injection(&account_id).await {
        Ok(acc) => acc,
        Err(err) => {
            notify_switch_telegram(
                trigger_source,
                format_switch_failure_tg_msg(trigger_source, &account_id, &err),
            );
            return Err(err);
        }
    };

    if let Err(rem_secs) = try_reserve_account_switch_cooldown() {
        let msg = format!(
            "切号冷却中（1 分钟内禁止连续切号），请在 {} 秒后再试",
            rem_secs
        );
        if trigger_source == SwitchTriggerSource::Telegram {
            notify_switch_telegram(trigger_source, format!("⏳ {}", msg));
        }
        return Err(msg);
    }
    let previous_current_id = tokio::task::spawn_blocking(modules::get_current_account_id)
        .await
        .ok()
        .and_then(|r| r.ok())
        .flatten();
    let is_running = tokio::task::spawn_blocking(modules::process::is_antigravity_running)
        .await
        .unwrap_or(false);

    modules::logger::log_info(&format!(
        "[Switch] 开始纯本地快照切号: source={}, target={}, client_running={}",
        trigger_source.label(),
        account.email,
        is_running,
    ));

    if is_running {
        // 切出热账号前先通过 2B 抓取最后一次实时配额落盘，再优雅关闭客户端
        antigravity_capsule::flush_current_hot_account_quota_before_switch().await;
        if let Err(err) = tokio::task::spawn_blocking(|| modules::process::close_antigravity(10))
            .await
            .map_err(|e| format!("关闭 Antigravity 任务失败: {}", e))
            .and_then(|inner| inner)
        {
            notify_switch_telegram(
                trigger_source,
                format_switch_failure_tg_msg(trigger_source, &account.email, &err),
            );
            return Err(err);
        }
    }

    let account_for_cred = account.clone();
    let prev_id_for_save = previous_current_id.clone();
    let write_res = tokio::task::spawn_blocking(move || {
        let mut backup_errors: Vec<String> = Vec::new();
        let prev_email = prev_id_for_save
            .as_deref()
            .and_then(|id| modules::load_account(id).ok())
            .map(|a| a.email);
        let prev_label = prev_email
            .clone()
            .unwrap_or_else(|| "本机当前登录态".to_string());

        // 关端释放锁后、写入目标账号前，先同步扫描一次 Token 用量，确保原热账号末尾调用及时入账不串号
        modules::token_usage::flush_before_account_switch(prev_email.as_deref());

        // 关端释放锁后，先尝试回存原热账号最新三端本地状态快照；若失败仅记告警与 TG 通知，不中断切号
        if prev_id_for_save.as_deref() != Some(account_for_cred.id.as_str()) {
            if let Err(err) = save_outgoing_hot_account_snapshot(prev_id_for_save.as_deref()) {
                modules::logger::log_warn(&format!(
                    "[Switch] 回存原热账号最新本地快照失败 ({}): {}",
                    prev_label, err
                ));
                backup_errors.push(format!("回存原账号快照失败: {}", err));
            }
        }

        let cred_backup = match modules::antigravity_credential::capture_desktop_credential_snapshot()
        {
            Ok(snap) => Some(snap),
            Err(err) => {
                modules::logger::log_warn(&format!("[Switch] 切前备份系统凭据失败: {}", err));
                backup_errors.push(format!("备份系统凭据失败: {}", err));
                None
            }
        };
        let db_path = legacy_antigravity_state_db_path().ok();
        let db_backup = match db_path.as_deref() {
            Some(p) => match modules::db::capture_state_db_auth_snapshot(p) {
                Ok(snap) => Some(snap),
                Err(err) => {
                    modules::logger::log_warn(&format!(
                        "[Switch] 切前备份 state.vscdb 失败: {}",
                        err
                    ));
                    backup_errors.push(format!("备份 state.vscdb 失败: {}", err));
                    None
                }
            },
            None => None,
        };
        let app_storage_path = modules::antigravity_paths::app_storage_json_path().ok();
        let app_storage_backup = match app_storage_path.as_deref() {
            Some(p) => match modules::db::capture_app_storage_onboarding_snapshot(p) {
                Ok(snap) => Some(snap),
                Err(err) => {
                    modules::logger::log_warn(&format!(
                        "[Switch] 切前备份 app_storage.json 失败: {}",
                        err
                    ));
                    backup_errors.push(format!("备份 app_storage.json 失败: {}", err));
                    None
                }
            },
            None => None,
        };

        if !backup_errors.is_empty() {
            notify_switch_telegram(
                trigger_source,
                format!(
                    "⚠️ 之前账号备份失败（已继续切换至 {}）\n之前账号：{}\n失败原因：{}",
                    account_for_cred.email,
                    prev_label,
                    backup_errors.join("；")
                ),
            );
        }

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
        if is_running {
            modules::logger::log_warn(&format!(
                "[Switch] 写入新账号快照失败 ({})，尝试重新拉起 Antigravity 恢复现场",
                write_err
            ));
            let _ = tokio::task::spawn_blocking(modules::process::launch_antigravity).await;
        }
        notify_switch_telegram(
            trigger_source,
            format_switch_failure_tg_msg(trigger_source, &account.email, &write_err),
        );
        return Err(write_err);
    }

    let commit_id = account.id.clone();
    let committed = tokio::task::spawn_blocking(move || {
        modules::account::commit_switched_account(&commit_id)
    })
    .await
    .map_err(|e| format!("提交切号状态任务失败: {}", e))??;

    modules::token_usage::record_explicit_account_switch(&committed.email);
    antigravity_capsule::invalidate_ls_quota_cache();
    antigravity_capsule::wake_capsule_now();
    events::emit(AppEvent::TokenUsageUpdated);

    let launch_res = tokio::task::spawn_blocking(modules::process::launch_antigravity)
        .await
        .map_err(|e| format!("启动 Antigravity 任务失败: {}", e))
        .and_then(|inner| inner);

    if let Err(err) = launch_res {
        modules::logger::log_error(&format!(
            "[Switch] 账号状态已切换，但自动启动 Antigravity 失败: {}",
            err
        ));
        notify_switch_telegram(
            trigger_source,
            format_switch_failure_tg_msg(
                trigger_source,
                &committed.email,
                &format!("状态已切换但启动客户端失败：{}", err),
            ),
        );
        return Err(format!("账号状态已写入，但启动 Antigravity 失败：{}", err));
    }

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
                "[Switch] 纯本地快照切号完成: source={}, target={}, total_s={:.1}, health={}",
                trigger_source.label(),
                committed.email,
                elapsed_secs,
                health_note
            ));
            notify_switch_telegram(
                trigger_source,
                format!(
                    "✅ 切号成功（{}）\n当前账号：{}\n健康检查：{}\n耗时：{:.1}s",
                    trigger_source.label(),
                    committed.email,
                    health_note,
                    elapsed_secs
                ),
            );
            Ok(committed)
        }
        Err(health_err) => {
            modules::logger::log_warn(&format!(
                "[Switch] 启动健康检查未通过: target={}, err={}",
                committed.email, health_err
            ));
            notify_switch_telegram(
                trigger_source,
                format_switch_failure_tg_msg(trigger_source, &committed.email, &health_err),
            );
            Err(health_err)
        }
    }
}

pub async fn switch_account(account_id: String) -> Result<models::Account, String> {
    let switched =
        perform_switch_account_internal(account_id, SwitchTriggerSource::MainUi).await?;
    events::emit(AppEvent::AccountsChanged);
    Ok(switched)
}

pub fn list_accounts_sync() -> Result<Vec<models::Account>, String> {
    modules::list_accounts()
}

pub fn get_current_account_id_sync() -> Result<Option<String>, String> {
    modules::get_current_account_id()
}

pub async fn delete_account(account_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || modules::delete_account(&account_id))
        .await
        .map_err(|e| format!("删除账号任务失败: {}", e))??;
    antigravity_capsule::wake_capsule_now();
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
    antigravity_capsule::wake_capsule_now();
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

pub async fn launch_antigravity_client() -> Result<u32, String> {
    let pid = tokio::task::spawn_blocking(modules::process::launch_antigravity)
        .await
        .map_err(|e| format!("启动客户端任务失败: {}", e))??;
    schedule_capsule_status_probe(Duration::from_millis(1500));
    Ok(pid)
}

/// 持有与切号相同的 `ANTIGRAVITY_SWITCH_GATE` 互斥锁，优雅重启原版 Antigravity 客户端（供 Telegram `/restart` 使用）
pub async fn restart_antigravity_client() -> Result<u32, String> {
    let _permit =
        modules::account::try_begin_antigravity_switch(&modules::account::ANTIGRAVITY_SWITCH_GATE)
            .map_err(|_| "正在切换账号或原生登录中，请稍后再重启客户端".to_string())?;
    let pid = tokio::task::spawn_blocking(|| {
        modules::process::close_antigravity(10)?;
        modules::process::launch_antigravity()
    })
    .await
    .map_err(|e| format!("重启客户端任务失败: {}", e))??;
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
    modules::token_usage::record_explicit_account_switch(&account.email);
    antigravity_capsule::wake_capsule_now();
    events::emit(AppEvent::AccountsChanged);
    Ok(account)
}

// ======================= 官方客户端原生登录捕获状态机（零 Google 云端请求） =======================

struct NativeLoginBackup {
    cred_snapshot: modules::antigravity_credential::DesktopCredentialSnapshot,
    db_path: Option<PathBuf>,
    db_snapshot: Option<modules::db::StateDbAuthSnapshot>,
    app_storage_path: Option<PathBuf>,
    app_storage_snapshot: Option<modules::db::AppStorageOnboardingSnapshot>,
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
        if let (Some(ref p), Some(ref snap)) = (&backup.app_storage_path, &backup.app_storage_snapshot)
        {
            let _ = modules::db::restore_app_storage_onboarding_snapshot(p, snap);
        }
        let _ = modules::account::restore_current_account_id(backup.previous_current_id);
        if backup.was_running {
            let _ = modules::process::launch_antigravity();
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

/// 启动官方桌面客户端原生登录捕获流程（零云端请求、零 CDP 参数；取消或提前关闭则原样回滚）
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
        antigravity_capsule::flush_current_hot_account_quota_before_switch().await;
    }

    // 1. 备份当前热账号三端快照，关端并暂清登录态，再以原版无 CDP 参数拉起官方客户端
    let prep_res = tokio::task::spawn_blocking(move || -> Result<NativeLoginBackup, String> {
        let previous_current_id = modules::get_current_account_id().ok().flatten();
        if was_running {
            modules::process::close_antigravity(10)?;
            let prev_email = previous_current_id
                .as_deref()
                .and_then(|id| modules::load_account(id).ok())
                .map(|a| a.email);
            modules::token_usage::flush_before_account_switch(prev_email.as_deref());
        }
        if let Err(err) = save_outgoing_hot_account_snapshot(previous_current_id.as_deref()) {
            modules::logger::log_warn(&format!(
                "[NativeLogin] 回存原活跃账号本地快照失败: {}",
                err
            ));
        }

        let cred_snapshot =
            modules::antigravity_credential::capture_desktop_credential_snapshot()?;
        let db_path = legacy_antigravity_state_db_path().ok();
        let db_snapshot = db_path
            .as_deref()
            .and_then(|p| modules::db::capture_state_db_auth_snapshot(p).ok());
        let app_storage_path = modules::antigravity_paths::app_storage_json_path().ok();
        let app_storage_snapshot = app_storage_path
            .as_deref()
            .and_then(|p| modules::db::capture_app_storage_onboarding_snapshot(p).ok());

        let clear_res = (|| -> Result<(), String> {
            modules::antigravity_credential::clear_antigravity_desktop_credentials()?;
            if let Some(ref p) = db_path {
                modules::db::clear_state_db_auth(p)?;
            }
            modules::process::launch_antigravity()?;
            Ok(())
        })();

        let backup = NativeLoginBackup {
            cred_snapshot,
            db_path,
            db_snapshot,
            app_storage_path,
            app_storage_snapshot,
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
            if let (Some(ref p), Some(ref snap)) =
                (&backup.app_storage_path, &backup.app_storage_snapshot)
            {
                let _ = modules::db::restore_app_storage_onboarding_snapshot(p, snap);
            }
            if backup.was_running {
                let _ = modules::process::launch_antigravity();
            }
            return Err(err);
        }

        Ok(backup)
    })
    .await
    .map_err(|e| format!("准备原生客户端登录环境失败: {}", e))??;

    modules::logger::log_info("[NativeLogin] 已暂清登录态并拉起原版官方 Antigravity，等待用户原生登录...");

    // 2. 每 1 秒轮询系统凭据（最长 10 分钟）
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
        "[NativeLogin] 已捕获新登录系统凭据，正在通过 2B 本地服务与本地状态读取邮箱、初始额度与完整快照...",
    );

    // 3. 最长等待 10 秒，通过 2B 本机直连与本地 state.vscdb / app_storage 读取邮箱与初始额度（零 Google 云端请求）
    let mut live_snap = antigravity_capsule::LocalLiveAccountSnapshot::default();
    let panel_deadline = Instant::now() + Duration::from_secs(10);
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

    // 4. 纯本地补齐邮箱（2B -> state.vscdb -> app_storage.json）并捕获三端完整黑盒快照
    let (local_db_email, local_app_email, full_snapshot) = tokio::task::spawn_blocking(|| {
        let db_email = modules::antigravity_paths::legacy_state_db_path()
            .ok()
            .and_then(|p| modules::db::read_state_db_user_email(&p));
        let app_email = modules::antigravity_paths::app_storage_json_path()
            .ok()
            .and_then(|p| modules::db::read_app_storage_last_login_email(&p));
        let snap = modules::db::capture_full_client_auth_snapshot().ok();
        (db_email, app_email, snap)
    })
    .await
    .unwrap_or((None, None, None));

    let email = live_snap
        .email
        .clone()
        .filter(|e| e.contains('@'))
        .or_else(|| local_db_email.filter(|e| e.contains('@')))
        .or_else(|| local_app_email.filter(|e| e.contains('@')));

    let Some(email) = email else {
        rollback_native_login_backup(prep_res).await;
        return Err(
            "已检测到登录凭据，但未能在官方客户端本地状态中读取到邮箱，已恢复原活跃账号，请待官方界面完全加载后重试"
                .to_string(),
        );
    };

    let token_data = models::TokenData::new(
        String::new(),
        captured_refresh_token,
        0,
        Some(email.clone()),
        live_snap.quota.as_ref().and_then(|q| q.project_id.clone()),
        None,
    );
    let display_name = live_snap.display_name.clone();
    let initial_quota = live_snap.quota.clone();

    let saved_account = tokio::task::spawn_blocking(move || -> Result<models::Account, String> {
        let mut acc = modules::account::upsert_account_full(
            email,
            display_name,
            token_data,
            initial_quota,
            None,
            None,
            Some(true),
            true,
        )?;
        if let Some(snap) = full_snapshot {
            modules::account::update_account_auth_snapshot(&acc.id, snap.clone())?;
            acc.auth_snapshot = Some(snap);
        }
        Ok(acc)
    })
    .await
    .map_err(|e| format!("保存新登录账号失败: {}", e))??;

    modules::token_usage::record_explicit_account_switch(&saved_account.email);
    antigravity_capsule::invalidate_ls_quota_cache();
    antigravity_capsule::wake_capsule_now();
    events::emit(AppEvent::AccountsChanged);
    events::emit(AppEvent::TokenUsageUpdated);
    modules::logger::log_info(&format!(
        "[NativeLogin] 官方客户端原生登录捕获成功: {} (has_snapshot={}, has_initial_quota={})",
        saved_account.email,
        saved_account.auth_snapshot.is_some(),
        saved_account.quota.is_some()
    ));
    Ok(saved_account)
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

pub async fn refresh_active_account_quota() -> Result<String, String> {
    antigravity_capsule::request_force_quota_refresh().await
}

pub fn query_token_usage_summary(
    range: modules::token_usage::UsageRange,
) -> modules::token_usage::UsageSummary {
    modules::token_usage::query_summary(range)
}

pub async fn refresh_token_usage_now() -> Result<bool, String> {
    let changed = tokio::task::spawn_blocking(modules::token_usage::sync_now)
        .await
        .map_err(|e| format!("同步 Token 用量任务失败: {}", e))??;
    events::emit(AppEvent::TokenUsageUpdated);
    Ok(changed)
}

pub async fn save_app_settings(
    settings: UserConfig,
    telegram_bot_token: Option<String>,
) -> Result<UserConfig, String> {
    let prev = config::get_user_config();

    if prev.launch_with_antigravity != settings.launch_with_antigravity {
        let follow = settings.launch_with_antigravity;
        tokio::task::spawn_blocking(move || {
            modules::process::sync_desktop_follow_launch_shortcut(follow)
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

    if prev.auto_switch_mode != saved.auto_switch_mode {
        antigravity_capsule::reset_auto_rotate_circuit_breaker();
        if saved.auto_switch_mode == "off" {
            antigravity_capsule::abort_pending_auto_rotate_silent();
        }
    }

    modules::telegram::sync_telegram_runtime();

    if let Ok(status) = tokio::task::spawn_blocking(antigravity_capsule::get_runtime_status).await {
        events::emit(AppEvent::CapsuleStatusChanged(status));
    }
    Ok(saved)
}

pub fn cancel_auto_switch_countdown() {
    antigravity_capsule::cancel_pending_auto_rotate_by_user();
}

pub async fn test_telegram_notification(
    token: String,
    chat_id: String,
) -> Result<String, String> {
    modules::telegram::send_test_notification(&token, &chat_id).await
}

/// 启动轻量后台运行态监听（零定时云端刷新，仅按需同步客户端运行态、系统深浅色与 Telegram 控制面）
pub fn start_background_schedulers() {
    modules::telegram::sync_telegram_runtime();
    modules::token_usage::start_background_sync();

    spawn(async {
        let mut last_status: Option<(bool, bool, bool)> = None;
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
                let key = (status.antigravity_running, status.hub_connected, busy);
                if last_status != Some(key) {
                    last_status = Some(key);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_preserving_existing_db_snapshot_never_wipes_valid_state_db_fields() {
        let existing = models::ClientAuthSnapshot {
            system_credential_raw: Some("old_cred".to_string()),
            state_db_oauth_token_b64: Some("valid_oauth_b64".to_string()),
            state_db_user_status_b64: Some("valid_status_b64".to_string()),
            state_db_enterprise_pref_b64: Some("valid_ent_b64".to_string()),
            ..Default::default()
        };
        let incoming = models::ClientAuthSnapshot {
            system_credential_raw: Some("new_cred".to_string()),
            state_db_oauth_token_b64: None,
            state_db_user_status_b64: None,
            state_db_enterprise_pref_b64: None,
            ..Default::default()
        };
        let merged = merge_preserving_existing_db_snapshot(incoming, Some(&existing));
        assert_eq!(merged.system_credential_raw.as_deref(), Some("new_cred"));
        assert_eq!(
            merged.state_db_oauth_token_b64.as_deref(),
            Some("valid_oauth_b64")
        );
        assert_eq!(
            merged.state_db_user_status_b64.as_deref(),
            Some("valid_status_b64")
        );
        assert_eq!(
            merged.state_db_enterprise_pref_b64.as_deref(),
            Some("valid_ent_b64")
        );
    }

    #[test]
    fn local_manual_switch_sources_suppress_telegram_notification() {
        assert!(!SwitchTriggerSource::MainUi.should_notify_telegram());
        assert!(SwitchTriggerSource::Telegram.should_notify_telegram());
        assert!(SwitchTriggerSource::AutoRotate.should_notify_telegram());
    }

    #[test]
    fn account_switch_cooldown_enforces_full_60s_window() {
        let base = Instant::now();
        let cooldown = Duration::from_secs(60);
        assert_eq!(compute_switch_cooldown_remaining_secs(None, base, cooldown), None);
        assert_eq!(
            compute_switch_cooldown_remaining_secs(Some(base), base, cooldown),
            Some(60)
        );
        assert_eq!(
            compute_switch_cooldown_remaining_secs(
                Some(base),
                base + Duration::from_secs(15) + Duration::from_millis(200),
                cooldown
            ),
            Some(45)
        );
        assert_eq!(
            compute_switch_cooldown_remaining_secs(
                Some(base),
                base + Duration::from_secs(59) + Duration::from_millis(500),
                cooldown
            ),
            Some(1)
        );
        assert_eq!(
            compute_switch_cooldown_remaining_secs(
                Some(base),
                base + Duration::from_secs(60),
                cooldown
            ),
            None
        );
    }
}
