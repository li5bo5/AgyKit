//! AgyKit 本地数据目录解析与历史 `.antigravity_cockpit` 目录兼容软链维护。
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

const DATA_DIR: &str = ".cockpit_tools";
const LEGACY_DATA_DIR: &str = ".antigravity_cockpit";
static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();
static COMPATIBILITY_TASKS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// 解析本机数据目录路径（保留旧 `.antigravity_cockpit` 数据目录兼容）
pub fn resolve_data_dir() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or("无法获取用户主目录")?;
    resolve_cached_root(&DATA_ROOT, &home)
}

/// 解析并确保本机数据目录已创建（全仓唯一数据目录入口）
pub fn get_data_dir() -> Result<PathBuf, String> {
    let data_dir = resolve_data_dir()?;
    if !data_dir.exists() {
        fs::create_dir_all(&data_dir).map_err(|e| format!("创建数据目录失败: {}", e))?;
    }
    Ok(data_dir)
}

struct RootSelection {
    path: PathBuf,
    compatibility: Option<(PathBuf, PathBuf)>,
}

fn metadata_if_present(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "读取数据目录状态失败 ({}): {error}",
            path.display()
        )),
    }
}

fn same_directory(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn is_symlink_or_reparse_point(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn select_root(base: &Path) -> Result<RootSelection, String> {
    let current = base.join(DATA_DIR);
    let legacy = base.join(LEGACY_DATA_DIR);
    // symlink_metadata 可检测失效链接，防止将其误判为全新安装并覆盖空目录
    let current_metadata = metadata_if_present(&current)?;
    let legacy_metadata = metadata_if_present(&legacy)?;
    if let Some(ref meta) = legacy_metadata {
        if !legacy.is_dir() {
            if is_symlink_or_reparse_point(meta)
                && fs::remove_dir(&legacy)
                    .or_else(|_| fs::remove_file(&legacy))
                    .is_ok()
            {
                // 失效悬空目录链接已自愈清理，平滑回退到新数据目录
            } else {
                return Err(format!("旧数据目录不可用: {}", legacy.display()));
            }
        } else {
            if current_metadata.is_some() && same_directory(&current, &legacy) {
                return Ok(RootSelection {
                    path: current,
                    compatibility: None,
                });
            }
            return Ok(RootSelection {
                path: legacy.clone(),
                compatibility: Some((current, legacy)),
            });
        }
    }
    if current_metadata.is_some() && !current.is_dir() {
        return Err(format!("数据目录不可用: {}", current.display()));
    }
    Ok(RootSelection {
        path: current,
        compatibility: None,
    })
}

fn resolve_cached_root(cache: &OnceLock<PathBuf>, base: &Path) -> Result<PathBuf, String> {
    if let Some(path) = cache.get() {
        return Ok(path.clone());
    }
    let selection = select_root(base)?;
    if cache.set(selection.path).is_ok() {
        if let Some((alias, legacy)) = selection.compatibility {
            schedule_compatibility_link(alias, legacy);
        }
    }
    Ok(cache.get().expect("successful root initialization").clone())
}

fn create_directory_link(target: &Path, alias: &Path) -> io::Result<()> {
    // Windows Junction 目录链接无需管理员权限或开发者模式
    junction::create(target, alias)
}

fn ensure_compatibility_link(alias: &Path, legacy: &Path) -> Result<(), String> {
    if metadata_if_present(alias)?.is_some() {
        return if same_directory(alias, legacy) {
            Ok(())
        } else {
            Err(format!("新目录已被占用，保留旧目录: {}", alias.display()))
        };
    }
    let target =
        fs::canonicalize(legacy).map_err(|error| format!("解析旧数据目录失败: {error}"))?;
    if !target.is_dir() {
        return Err("旧数据目录不可用".to_owned());
    }
    let result = create_directory_link(&target, alias);
    if same_directory(alias, legacy) {
        return Ok(());
    }
    Err(format!(
        "创建数据目录兼容链接失败 ({}): {}",
        alias.display(),
        result
            .err()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "链接目标不一致".into())
    ))
}

fn claim_compatibility_task(alias: &Path) -> bool {
    COMPATIBILITY_TASKS
        .lock()
        .map(|mut tasks| tasks.insert(alias.to_path_buf()))
        .unwrap_or(false)
}

fn schedule_compatibility_link(alias: PathBuf, legacy: PathBuf) {
    if !claim_compatibility_task(&alias) {
        return;
    }
    let task_alias = alias.clone();
    let result = std::thread::Builder::new()
        .name("agykit-data-path-compat".into())
        .spawn(move || {
            for attempt in 0..3 {
                match ensure_compatibility_link(&task_alias, &legacy) {
                    Ok(()) => {
                        crate::modules::logger::log_info(&format!(
                            "[DataPaths] 新目录入口已就绪，保留现有数据路径: {}",
                            task_alias.display()
                        ));
                        return;
                    }
                    Err(error) => {
                        if attempt == 2 {
                            crate::modules::logger::log_warn(&format!(
                                "[DataPaths] 静默兼容未完成，继续使用旧目录，下次启动重试: {error}"
                            ));
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(1 << attempt));
            }
        });
    if result.is_err() {
        if let Ok(mut tasks) = COMPATIBILITY_TASKS.lock() {
            tasks.remove(&alias);
        }
    }
}
