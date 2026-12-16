use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

fn legacy_default_user_data_dir() -> Result<PathBuf, String> {
    let roaming_dir =
        crate::utils::config_dir().ok_or_else(|| "无法获取 Roaming AppData 目录".to_string())?;
    Ok(roaming_dir.join("Antigravity"))
}

pub fn legacy_state_db_path() -> Result<PathBuf, String> {
    Ok(legacy_default_user_data_dir()?
        .join("User")
        .join("globalStorage")
        .join("state.vscdb"))
}

pub fn app_storage_json_path() -> Result<PathBuf, String> {
    Ok(legacy_default_user_data_dir()?.join("app_storage.json"))
}

pub fn gemini_antigravity_dir() -> Option<PathBuf> {
    Some(crate::utils::home_dir()?.join(".gemini").join("antigravity"))
}

pub fn daemon_dir() -> Option<PathBuf> {
    Some(gemini_antigravity_dir()?.join("daemon"))
}

pub fn conversations_dir() -> Option<PathBuf> {
    Some(gemini_antigravity_dir()?.join("conversations"))
}

pub fn conversation_summaries_db_path() -> Option<PathBuf> {
    Some(gemini_antigravity_dir()?.join("conversation_summaries.db"))
}

/// 基于 `.db` 与 `.db-wal` 的 `mtime + size` 生成零 IO 跳过指纹
pub fn db_fingerprint(db_path: &Path) -> Option<String> {
    let meta = fs::metadata(db_path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut wal_str = "0:0".to_string();
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    if let Ok(wmeta) = fs::metadata(&wal_path) {
        let wmtime = wmeta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        wal_str = format!("{}:{}", wmtime, wmeta.len());
    }
    Some(format!("{}:{}:{}", mtime, meta.len(), wal_str))
}

pub fn db_latest_mtime_sec(db_path: &Path) -> f64 {
    let read_sec = |p: &Path| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    };
    let base = read_sec(db_path);
    let wal = read_sec(&PathBuf::from(format!("{}-wal", db_path.display())));
    base.max(wal)
}
