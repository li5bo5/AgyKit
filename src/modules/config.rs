use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

const CONFIG_FILE_NAME: &str = "config.json";
const TELEGRAM_TOKEN_FILE_NAME: &str = "telegram-bot-token.enc";

fn default_theme() -> String {
    "system".to_string()
}

fn default_auto_switch_mode() -> String {
    "off".to_string()
}

fn default_true() -> bool {
    true
}

fn default_quota_refresh_minutes() -> u32 {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConfig {
    /// "light" | "dark" | "system"
    #[serde(default = "default_theme")]
    pub theme: String,
    /// 顶栏悬浮窗开关（序列化名沿用 capsuleEnabled 保持历史配置兼容）
    #[serde(default = "default_true")]
    pub capsule_enabled: bool,
    /// "off" | "gemini" | "claude" | "both"
    #[serde(default = "default_auto_switch_mode")]
    pub auto_switch_mode: String,
    /// 定时强刷间隔（分钟）：0（关闭）| 1 | 3 | 5 | 10
    #[serde(default = "default_quota_refresh_minutes")]
    pub quota_refresh_minutes: u32,
    #[serde(default)]
    pub telegram_enabled: bool,
    /// 白名单 Chat ID，支持逗号、分号或空白分隔多个 ID
    #[serde(default)]
    pub telegram_chat_id: String,
    #[serde(default)]
    pub hide_tray: bool,
    #[serde(default)]
    pub launch_with_antigravity: bool,
    /// 为空时自动探测 Antigravity.exe 路径
    #[serde(default)]
    pub antigravity_app_path: String,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            capsule_enabled: true,
            auto_switch_mode: default_auto_switch_mode(),
            quota_refresh_minutes: default_quota_refresh_minutes(),
            telegram_enabled: false,
            telegram_chat_id: String::new(),
            hide_tray: false,
            launch_with_antigravity: false,
            antigravity_app_path: String::new(),
        }
    }
}

fn sanitize_config(mut cfg: UserConfig) -> UserConfig {
    cfg.theme = match cfg.theme.trim().to_ascii_lowercase().as_str() {
        "light" => "light".to_string(),
        "dark" => "dark".to_string(),
        _ => "system".to_string(),
    };
    cfg.auto_switch_mode = match cfg.auto_switch_mode.trim().to_ascii_lowercase().as_str() {
        "gemini" => "gemini".to_string(),
        "claude" => "claude".to_string(),
        "both" => "both".to_string(),
        _ => "off".to_string(),
    };
    cfg.quota_refresh_minutes = match cfg.quota_refresh_minutes {
        0 | 1 | 3 | 5 | 10 => cfg.quota_refresh_minutes,
        _ => default_quota_refresh_minutes(),
    };
    cfg.telegram_chat_id = cfg.telegram_chat_id.trim().to_string();
    cfg.antigravity_app_path = cfg.antigravity_app_path.trim().to_string();
    cfg
}

#[derive(Debug, Clone)]
enum ConfigCache {
    Unloaded,
    Loaded(UserConfig),
    Degraded { reason: String },
}

fn config_cache() -> &'static RwLock<ConfigCache> {
    static CACHE: OnceLock<RwLock<ConfigCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(ConfigCache::Unloaded))
}

fn config_file_path() -> Result<PathBuf, String> {
    let dir = crate::modules::data_paths::resolve_data_dir()?;
    Ok(dir.join(CONFIG_FILE_NAME))
}

fn telegram_token_file_path() -> Result<PathBuf, String> {
    let dir = crate::modules::data_paths::resolve_data_dir()?;
    Ok(dir.join(TELEGRAM_TOKEN_FILE_NAME))
}

fn load_config_state_from_path(path: &Path) -> ConfigCache {
    if !path.is_file() {
        return ConfigCache::Loaded(UserConfig::default());
    }
    match fs::read_to_string(path) {
        Ok(content) => {
            match crate::modules::atomic_write::parse_json_with_auto_restore::<UserConfig>(
                path, &content,
            ) {
                Ok(parsed) => ConfigCache::Loaded(sanitize_config(parsed)),
                Err(err) => {
                    crate::modules::logger::log_warn(&format!(
                        "[Config] 配置文件解析与备份恢复均失败，进入只读熔断态（保护磁盘原文件）: {}",
                        err
                    ));
                    ConfigCache::Degraded { reason: err }
                }
            }
        }
        Err(err) => {
            let reason = err.to_string();
            crate::modules::logger::log_warn(&format!(
                "[Config] 读取配置文件失败，进入只读熔断态: {}",
                reason
            ));
            ConfigCache::Degraded { reason }
        }
    }
}

pub fn get_user_config() -> UserConfig {
    if let Ok(guard) = config_cache().read() {
        match &*guard {
            ConfigCache::Loaded(cfg) => return cfg.clone(),
            ConfigCache::Degraded { .. } => return UserConfig::default(),
            ConfigCache::Unloaded => {}
        }
    }
    let state = match config_file_path() {
        Ok(path) => load_config_state_from_path(&path),
        Err(err) => ConfigCache::Degraded { reason: err },
    };
    let result = match &state {
        ConfigCache::Loaded(cfg) => cfg.clone(),
        ConfigCache::Degraded { .. } | ConfigCache::Unloaded => UserConfig::default(),
    };
    if let Ok(mut guard) = config_cache().write() {
        *guard = state;
    }
    result
}

pub fn save_user_config(config: &UserConfig) -> Result<UserConfig, String> {
    let path = config_file_path()?;
    // 未加载时先校验磁盘原文件，损坏则熔断禁覆写以保留可抢救配置
    let is_degraded = {
        let state_opt = config_cache().read().ok().map(|g| g.clone());
        match state_opt {
            Some(ConfigCache::Degraded { reason }) => Some(reason),
            Some(ConfigCache::Unloaded) => match load_config_state_from_path(&path) {
                ConfigCache::Degraded { reason } => {
                    if let Ok(mut g) = config_cache().write() {
                        *g = ConfigCache::Degraded {
                            reason: reason.clone(),
                        };
                    }
                    Some(reason)
                }
                loaded => {
                    if let Ok(mut g) = config_cache().write() {
                        *g = loaded;
                    }
                    None
                }
            },
            _ => None,
        }
    };
    if let Some(reason) = is_degraded {
        return Err(format!(
            "原配置文件已损坏并触发保护熔断（{}），为防止丢失原有设置已禁止覆写，请先修复或移除 {}",
            reason,
            path.display()
        ));
    }

    let sanitized = sanitize_config(config.clone());
    let content = serde_json::to_string_pretty(&sanitized)
        .map_err(|e| format!("序列化配置失败: {}", e))?;
    crate::modules::atomic_write::write_string_atomic(&path, &content)
        .map_err(|e| format!("写入配置文件失败: {}", e))?;
    if let Ok(mut guard) = config_cache().write() {
        *guard = ConfigCache::Loaded(sanitized.clone());
    }
    Ok(sanitized)
}

pub fn get_telegram_bot_token() -> String {
    let Ok(path) = telegram_token_file_path() else {
        return String::new();
    };
    match crate::modules::secure_account_storage::read_encrypted_secret_string(&path) {
        Ok(Some(token)) => token,
        Ok(None) => String::new(),
        Err(err) => {
            crate::modules::logger::log_warn(&format!(
                "[Config] 读取加密的 Telegram Bot Token 失败: {}",
                err
            ));
            String::new()
        }
    }
}

/// 独立 AES-256-GCM 密文落盘且不生成 .bak，避免写入明文 config.json
pub fn save_telegram_bot_token(token: &str) -> Result<(), String> {
    let path = telegram_token_file_path()?;
    crate::modules::secure_account_storage::write_encrypted_secret_string(
        &path,
        "telegram-bot-token",
        token,
    )
}

pub fn parse_telegram_chat_ids(raw: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    for part in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let trimmed = part.trim();
        if let Ok(id) = trimmed.parse::<i64>() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn legacy_auto_refresh_minutes_is_ignored_and_new_defaults_apply() {
        let legacy_json = r#"{"theme":"dark","autoRefreshMinutes":5,"hookAccountEnabled":true,"capsuleEnabled":false,"autoResumeAfterSwitch":true,"autoUpdateOnIdle":true}"#;
        let parsed: UserConfig = serde_json::from_str(legacy_json).unwrap();
        let cfg = sanitize_config(parsed);
        assert_eq!(cfg.theme, "dark");
        assert!(!cfg.capsule_enabled);
        assert_eq!(cfg.auto_switch_mode, "off");
        assert_eq!(cfg.quota_refresh_minutes, 3);
        assert!(!cfg.telegram_enabled);
    }

    #[test]
    fn quota_refresh_minutes_sanitizes_invalid_values_to_default() {
        for valid in [0u32, 1, 3, 5, 10] {
            let cfg = UserConfig {
                quota_refresh_minutes: valid,
                ..UserConfig::default()
            };
            assert_eq!(sanitize_config(cfg).quota_refresh_minutes, valid);
        }
        for invalid in [2u32, 4, 7, 15, 60] {
            let cfg = UserConfig {
                quota_refresh_minutes: invalid,
                ..UserConfig::default()
            };
            assert_eq!(sanitize_config(cfg).quota_refresh_minutes, 3);
        }
    }

    #[test]
    fn corrupted_config_without_backup_enters_degraded_state() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("agykit_cfg_test_{}", unique));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        fs::write(&cfg_path, "{broken json").unwrap();

        let state = load_config_state_from_path(&cfg_path);
        assert!(matches!(state, ConfigCache::Degraded { .. }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_telegram_chat_ids_supports_multi_delimiters() {
        assert_eq!(
            parse_telegram_chat_ids("123456, -1009988; 123456 7788"),
            vec![123456, -1009988, 7788]
        );
    }
}
