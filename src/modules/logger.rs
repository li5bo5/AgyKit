use crate::modules::data_paths::get_data_dir;
use chrono::{DateTime, Duration, Local};
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

const APP_LOG_FILE_PREFIX: &str = "app.log";
const LOG_RETENTION_DAYS: i64 = 3;

static LOG_GUARD: OnceLock<Mutex<Option<WorkerGuard>>> = OnceLock::new();

struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let now = chrono::Local::now();
        write!(w, "{}", now.to_rfc3339())
    }
}

fn get_log_dir() -> Result<PathBuf, String> {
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

    let app_file_layer = fmt::Layer::new()
        .with_writer(app_non_blocking)
        .with_target(false)
        .with_level(true)
        .with_timer(LocalTimer);

    let filter_layer =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    #[cfg(debug_assertions)]
    let init_ok = {
        let console_layer = fmt::Layer::new()
            .with_target(false)
            .with_thread_ids(false)
            .with_level(true)
            .with_timer(LocalTimer);
        tracing_subscriber::registry()
            .with(filter_layer)
            .with(console_layer)
            .with(app_file_layer)
            .try_init()
            .is_ok()
    };

    #[cfg(not(debug_assertions))]
    let init_ok = tracing_subscriber::registry()
        .with(filter_layer)
        .with(app_file_layer)
        .try_init()
        .is_ok();

    if !init_ok {
        return;
    }

    if let Ok(mut guard) = LOG_GUARD.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(app_guard);
    }

    info!("日志系统已完成初始化");

    // 后台清理过期日志，避免阻塞启动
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
    Ok(sanitize_message(&tail).into_owned())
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

fn is_tg_secret_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn mask_tg_bot_tokens(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut emitted = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b':' {
            i += 1;
            continue;
        }

        let mut digits_start = i;
        while digits_start > emitted && bytes[digits_start - 1].is_ascii_digit() {
            digits_start -= 1;
        }
        let digit_count = i - digits_start;

        let mut secret_end = i + 1;
        while secret_end < bytes.len() && is_tg_secret_byte(bytes[secret_end]) {
            secret_end += 1;
        }
        let secret_len = secret_end - (i + 1);

        if (6..=15).contains(&digit_count) && secret_len >= 20 {
            let match_start = if digits_start >= emitted + 3
                && bytes[digits_start - 3..digits_start].eq_ignore_ascii_case(b"bot")
            {
                digits_start - 3
            } else {
                digits_start
            };
            let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[emitted..match_start]);
            buf.push_str("<tg_bot_token>");
            emitted = secret_end;
            i = secret_end;
        } else {
            i = secret_end;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&input[emitted..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'-'
}

fn mask_emails(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut emitted = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }

        let mut local_start = i;
        while local_start > emitted && is_email_local_byte(bytes[local_start - 1]) {
            local_start -= 1;
        }
        while local_start < i && !is_email_word_byte(bytes[local_start]) {
            local_start += 1;
        }

        let mut raw_domain_end = i + 1;
        while raw_domain_end < bytes.len() && is_email_domain_byte(bytes[raw_domain_end]) {
            raw_domain_end += 1;
        }
        let mut domain_end = raw_domain_end;
        while domain_end > i + 1 && matches!(bytes[domain_end - 1], b'.' | b'-') {
            domain_end -= 1;
        }

        let valid_right_boundary = domain_end >= bytes.len() || bytes[domain_end] != b'_';
        let valid_domain = if valid_right_boundary && local_start < i && domain_end > i + 1 {
            let domain = &input[i + 1..domain_end];
            match domain.rsplit_once('.') {
                Some((host_prefix, tld)) => {
                    !host_prefix.is_empty()
                        && tld.len() >= 2
                        && tld.bytes().all(|b| b.is_ascii_alphabetic())
                }
                None => false,
            }
        } else {
            false
        };

        if valid_domain {
            let local = &input[local_start..i];
            let domain = &input[i + 1..domain_end];
            let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[emitted..local_start]);
            buf.push_str(&mask_local_part(local));
            buf.push('@');
            buf.push_str(&mask_domain_part(domain));
            emitted = domain_end;
            i = domain_end;
        } else {
            i = raw_domain_end;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&input[emitted..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn sanitize_message(message: &str) -> Cow<'_, str> {
    let after_tokens = if message.contains(':') {
        mask_tg_bot_tokens(message)
    } else {
        Cow::Borrowed(message)
    };
    if !after_tokens.contains('@') {
        return after_tokens;
    }
    match after_tokens {
        Cow::Borrowed(s) => mask_emails(s),
        Cow::Owned(s) => match mask_emails(&s) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(masked) => Cow::Owned(masked),
        },
    }
}

fn mask_local_part(local: &str) -> String {
    let mut it = local.chars();
    let Some(c0) = it.next() else {
        return "***".to_string();
    };
    let Some(c1) = it.next() else {
        return "*".to_string();
    };
    let Some(c2) = it.next() else {
        return format!("{}*", c0);
    };
    match it.next_back() {
        None => format!("{}*{}", c0, c2),
        Some(last) => format!("{}{}***{}", c0, c1, last),
    }
}

fn mask_domain_part(domain: &str) -> String {
    match domain.split_once('.') {
        Some((head, tail)) if !tail.is_empty() => format!("{}.{}", mask_domain_head(head), tail),
        _ => mask_domain_head(domain),
    }
}

fn mask_domain_head(head: &str) -> String {
    let mut it = head.chars();
    let Some(c0) = it.next() else {
        return "***".to_string();
    };
    if it.next().is_none() {
        return "*".to_string();
    }
    match it.next_back() {
        None => format!("{}*", c0),
        Some(last) => format!("{}***{}", c0, last),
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
        assert!(cleaned_raw.contains("al***e@g***l.com"));
    }

    #[test]
    fn sanitize_message_zero_copy_on_clean_text_and_handles_cjk_and_punctuation() {
        let plain = "2026-12-03T16:46:17+08:00 [Switch] 普通中文状态日志 @coordinator";
        let res = sanitize_message(plain);
        assert!(matches!(res, Cow::Borrowed(_)));
        assert_eq!(res.as_ref(), plain);

        let mixed = "切换至：li5bo5+tag@sub.gmail.com. 备用 <a@b.co> 与 ab@gm.io、abc@gma.org";
        let masked = sanitize_message(mixed);
        assert_eq!(
            masked.as_ref(),
            "切换至：li***g@s***b.gmail.com. 备用 <*@*.co> 与 a*@g*.io、a*c@g***a.org"
        );
        // 二次脱敏幂等，不破坏已脱敏内容
        assert_eq!(sanitize_message(&masked).as_ref(), masked.as_ref());
    }
}
