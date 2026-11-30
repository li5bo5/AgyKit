use std::path::PathBuf;

fn legacy_default_user_data_dir() -> Result<PathBuf, String> {
    let roaming_dir = dirs::config_dir().ok_or_else(|| "无法获取 Roaming AppData 目录".to_string())?;
    Ok(roaming_dir.join("Antigravity"))
}

pub fn legacy_state_db_path() -> Result<PathBuf, String> {
    Ok(legacy_default_user_data_dir()?
        .join("User")
        .join("globalStorage")
        .join("state.vscdb"))
}

/// 返回 `%APPDATA%\Antigravity\app_storage.json` 路径（Antigravity 2.0 引导态与本地偏好存储）
pub fn app_storage_json_path() -> Result<PathBuf, String> {
    Ok(legacy_default_user_data_dir()?.join("app_storage.json"))
}
