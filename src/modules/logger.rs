use crate::modules::data_paths::get_data_dir;
use chrono::{DateTime, Duration, Local};
use regex::{Captures, Regex};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

const APP_LOG_FILE_PREFIX: &str = "app.log";
const LOG_RETENTION_DAYS: i64 = 3;

static LOG_GUARD: OnceLock<Mutex<Option<WorkerGuard>>> = OnceLock::new();
static EMAIL_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b")
        .expect("email regex should be valid")
});
static TG_BOT_TOKEN_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:bot)?\d{6,15}:[A-Za-z0-9_\-]{20,}").expect("tg token regex should be valid")
});

struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let now = chrono::Local::now();
        write!(w, "{}", now.to_rfc3339())
    }
}

pub fn get_log_dir() -> Result<PathBuf, String> {
    let data_dir = get_data_dir()?;
    let log_dir = data_dir.join("logs");

    if !log_dir.exists() {
        fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {}", e))?;
    }

    Ok(log_dir)
}

fn is_log_file_with_prefix(name: &str, prefix: &str) -> bool {
    name == prefix
        || name
            .strip_prefix(prefix)
            .map(|suffix| suffix.starts_with('.'))
            .unwrap_or(false)
}

fn is_managed_log_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| is_log_file_with_prefix(name, APP_LOG_FILE_PREFIX))
        .unwrap_or(false)
}

fn cleanup_expired_logs(log_dir: &Path) {
    let cutoff = Local::now() - Duration::days(LOG_RETENTION_DAYS);
    let entries = match fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(err) => {
            warn!("读取日志目录失败，跳过清理: {}", err);
            return;
        }
    };

    let mut removed_count = 0usize;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                warn!("读取日志文件失败，已忽略: {}", err);
                continue;
            }
        };

        let path = entry.path();
        if !path.is_file() || !is_managed_log_file(&path) {
            continue;
        }

        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                warn!("读取日志元数据失败，已忽略: {:?}, {}", path, err);
                continue;
            }
        };

        let modified_at = match metadata.modified() {
            Ok(time) => {
                let dt: DateTime<Local> = time.into();
                dt
            }
            Err(err) => {
                warn!("读取日志修改时间失败，已忽略: {:?}, {}", path, err);
                continue;
            }
        };

        if modified_at >= cutoff {
            continue;
        }

        match fs::remove_file(&path) {
            Ok(_) => removed_count += 1,
            Err(err) => warn!("删除过期日志失败，已忽略: {:?}, {}", path, err),
        }
    }

    if removed_count > 0 {
        info!(
            "日志清理完成：删除 {} 个超过 {} 天的日志文件",
            removed_count, LOG_RETENTION_DAYS
        );
    }
}

/// 初始化日志系统
pub fn init_logger() {
    let log_dir = match get_log_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("无法初始化日志目录: {}", e);
            return;
        }
    };

    let app_file_appender = tracing_appender::rolling::daily(log_dir.clone(), APP_LOG_FILE_PREFIX);
    let (app_non_blocking, app_guard) = tracing_appender::non_blocking(app_file_appender);
    let console_layer = fmt::Layer::new()
        .with_target(false)
        .with_thread_ids(false)
        .with_level(true)
        .with_timer(LocalTimer);

    let app_file_layer = fmt::Layer::new()
        .with_writer(app_non_blocking)
        .with_ansi(false)
        .with_target(false)
        .with_level(true)
        .with_timer(LocalTimer);

    let filter_layer =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::registry()
        .with(filter_layer)
        .with(console_layer)
        .with(app_file_layer)
        .try_init();

    if let Ok(mut guard) = LOG_GUARD.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(app_guard);
    }

    info!("日志系统已完成初始化");

    // 日志清理移至后台线程，不阻塞启动
    std::thread::spawn(move || {
        cleanup_expired_logs(&log_dir);
    });
}

/// 进程退出前主动释放非阻塞日志守卫，确保尾部缓冲日志全部落盘
pub fn shutdown_logger() {
    if let Some(lock) = LOG_GUARD.get() {
        if let Ok(mut guard) = lock.lock() {
            let _ = guard.take();
        }
    }
}

/// 读取最新日志文件末尾 N 行（用于 Telegram `/logs` 与切号失败诊断回传，已自动脱敏）
pub fn read_recent_log_lines(max_lines: usize) -> Result<String, String> {
    let log_dir = get_log_dir()?;
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let entries = fs::read_dir(&log_dir).map_err(|e| format!("读取日志目录失败: {}", e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || !is_managed_log_file(&path) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, path));
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    let Some((_, latest)) = candidates.first() else {
        return Ok("暂无本地日志文件".to_string());
    };
    let content =
        fs::read_to_string(latest).map_err(|e| format!("读取日志文件失败: {}", e))?;
    let lines: Vec<&str> = content.lines().collect();
    let count = max_lines.max(1);
    let start = lines.len().saturating_sub(count);
    let tail = lines[start..].join("\n");
    Ok(sanitize_message(&tail))
}

pub fn log_info(message: &str) {
    info!("{}", sanitize_message(message));
}

pub fn log_warn(message: &str) {
    warn!("{}", sanitize_message(message));
}

pub fn log_error(message: &str) {
    error!("{}", sanitize_message(message));
}

fn sanitize_message(message: &str) -> String {
    let masked_tokens = TG_BOT_TOKEN_REGEX.replace_all(message, "<tg_bot_token>");
    EMAIL_REGEX
        .replace_all(&masked_tokens, |caps: &Captures| mask_email(&caps[0]))
        .to_string()
}

fn mask_email(email: &str) -> String {
    let (local, domain) = match email.split_once('@') {
        Some(parts) => parts,
        None => return email.to_string(),
    };

    format!("{}@{}", mask_local_part(local), mask_domain_part(domain))
}

fn mask_local_part(local: &str) -> String {
    let chars: Vec<char> = local.chars().collect();
    match chars.len() {
        0 => "***".to_string(),
        1 => "*".to_string(),
        2 => format!("{}*", chars[0]),
        3 => format!("{}*{}", chars[0], chars[2]),
        _ => format!("{}{}***{}", chars[0], chars[1], chars[chars.len() - 1]),
    }
}

fn mask_domain_part(domain: &str) -> String {
    let mut parts = domain.split('.');
    let head = parts.next().unwrap_or_default();
    let tail = parts.collect::<Vec<&str>>();

    let masked_head = mask_domain_head(head);
    if tail.is_empty() {
        masked_head
    } else {
        format!("{}.{}", masked_head, tail.join("."))
    }
}

fn mask_domain_head(head: &str) -> String {
    let chars: Vec<char> = head.chars().collect();
    match chars.len() {
        0 => "***".to_string(),
        1 => "*".to_string(),
        2 => format!("{}*", chars[0]),
        _ => format!("{}***{}", chars[0], chars[chars.len() - 1]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_message_masks_telegram_bot_url_and_raw_token() {
        let url_err = "轮询网络异常: error sending request for url (https://api.telegram.org/bot841234567:AAHxyz_1234567890abcdefghi/getUpdates?timeout=25)";
        let cleaned = sanitize_message(url_err);
        assert!(!cleaned.contains("841234567"));
        assert!(!cleaned.contains("AAHxyz_1234567890abcdefghi"));
        assert!(cleaned.contains("<tg_bot_token>"));

        let raw_tok = "token=841234567:AAHxyz_1234567890abcdefghi user=alice@gmail.com";
        let cleaned_raw = sanitize_message(raw_tok);
        assert!(!cleaned_raw.contains("841234567"));
        assert!(!cleaned_raw.contains("alice@gmail.com"));
        assert!(cleaned_raw.contains("<tg_bot_token>"));
    }
}
