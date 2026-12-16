use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const DATA_DIR: &str = ".cockpit_tools";
const LEGACY_DATA_DIR: &str = ".antigravity_cockpit";
static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn resolve_data_dir() -> Result<PathBuf, String> {
    if let Some(path) = DATA_ROOT.get() {
        return Ok(path.clone());
    }
    let home = crate::utils::home_dir().ok_or("无法获取用户主目录")?;
    let resolved = select_data_root(&home)?;
    let _ = DATA_ROOT.set(resolved);
    Ok(DATA_ROOT.get().expect("data root initialized").clone())
}

pub fn get_data_dir() -> Result<PathBuf, String> {
    let data_dir = resolve_data_dir()?;
    if !data_dir.exists() {
        fs::create_dir_all(&data_dir).map_err(|e| format!("创建数据目录失败: {}", e))?;
    }
    Ok(data_dir)
}

fn select_data_root(base: &Path) -> Result<PathBuf, String> {
    let current = base.join(DATA_DIR);
    if current.is_dir() {
        return Ok(current);
    }
    if fs::symlink_metadata(&current).is_ok() {
        return Err(format!("数据目录不可用: {}", current.display()));
    }
    // 零依赖只读兼容：仅当新目录不存在且旧前身目录有效时直接沿用旧目录
    let legacy = base.join(LEGACY_DATA_DIR);
    if legacy.is_dir() {
        return Ok(legacy);
    }
    Ok(current)
}
