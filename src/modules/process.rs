//! Antigravity 客户端进程发现、优雅关闭、纯净原版启动与快捷方式维护模块

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use sysinfo::{ProcessesToUpdate, System};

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

/// 将路径规范化为适合做 Windows 组件前缀比较的 PathBuf（统一小写与反斜杠）
fn normalize_windows_path(path: &Path) -> PathBuf {
    let s = path
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    PathBuf::from(s)
}

/// 从运行中的 Antigravity 主进程反查真实可执行文件路径（兜底非常规安装目录）
fn detect_running_antigravity_exe() -> Option<PathBuf> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing()
            .with_exe(sysinfo::UpdateKind::OnlyIfNotSet)
            .with_cmd(sysinfo::UpdateKind::OnlyIfNotSet),
    );

    for process in system.processes().values() {
        let proc_name = process.name().to_string_lossy().to_ascii_lowercase();
        if proc_name != "antigravity.exe" {
            continue;
        }
        let cmd_joined = process
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(" ");
        if is_antigravity_sub_or_sidecar_cmd(&cmd_joined) {
            continue;
        }
        if let Some(exe) = process.exe() {
            if exe.is_file() {
                return Some(exe.to_path_buf());
            }
        }
    }
    None
}

fn is_antigravity_sub_or_sidecar_cmd(cmd_joined_lower: &str) -> bool {
    cmd_joined_lower.contains("--type=")
        || cmd_joined_lower.contains("--import=")
        || cmd_joined_lower.contains("sidecar_sdk")
        || cmd_joined_lower.contains("crashpad")
        || cmd_joined_lower.contains("register_loader.js")
        || cmd_joined_lower.contains("main.mjs")
}

/// 发现本机 Antigravity.exe 可执行文件路径
pub fn resolve_antigravity_exe() -> Option<PathBuf> {
    let cfg = crate::modules::config::get_user_config();
    let configured = cfg.antigravity_app_path.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        if p.is_file() {
            return Some(p);
        }
    }

    #[cfg(target_os = "windows")]
    {
        let local_app_data = std::env::var("LOCALAPPDATA")
            .ok()
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir);
        if let Some(local) = local_app_data {
            let candidate = local
                .join("Programs")
                .join("antigravity")
                .join("Antigravity.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    detect_running_antigravity_exe()
}

/// 收集正在运行的 Antigravity 主进程 PID（精准过滤 Chromium 子进程与残留孤儿 sidecar_sdk 进程）
pub fn collect_antigravity_main_pids() -> Vec<u32> {
    let Some(expected_exe) = resolve_antigravity_exe() else {
        return Vec::new();
    };
    collect_main_pids_for_exe(&expected_exe)
}

fn collect_main_pids_for_exe(expected_exe: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    let Some(expected_name) = expected_exe.file_name().and_then(|n| n.to_str()) else {
        return pids;
    };
    let expected_name_lower = expected_name.to_ascii_lowercase();
    let expected_norm = normalize_windows_path(expected_exe);

    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing()
            .with_exe(sysinfo::UpdateKind::OnlyIfNotSet)
            .with_cmd(sysinfo::UpdateKind::OnlyIfNotSet),
    );

    for (pid, process) in system.processes() {
        let proc_name = process.name().to_string_lossy().to_ascii_lowercase();
        if proc_name != expected_name_lower {
            continue;
        }
        let cmd_joined = process
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(" ");
        if is_antigravity_sub_or_sidecar_cmd(&cmd_joined) {
            continue;
        }
        if let Some(exe) = process.exe() {
            if normalize_windows_path(exe) == expected_norm {
                pids.push(pid.as_u32());
            }
        }
    }
    pids.sort();
    pids.dedup();
    pids
}

/// 轻量检测 Antigravity 客户端是否正在运行
pub fn is_antigravity_running() -> bool {
    !collect_antigravity_main_pids().is_empty()
}

/// 收集当前存活的官方 Antigravity `language_server.exe` PID（供 2B 精准匹配 `daemon/hub_<port>.json`）
pub fn collect_antigravity_language_server_pids() -> Vec<u32> {
    let install_dir_norm = resolve_antigravity_exe()
        .and_then(|exe| exe.parent().map(normalize_windows_path));

    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing().with_exe(sysinfo::UpdateKind::OnlyIfNotSet),
    );

    let mut pids = Vec::new();
    for (pid, process) in system.processes() {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("language_server") {
            continue;
        }
        let path_ok = match (&install_dir_norm, process.exe()) {
            (Some(dir), Some(exe)) if !dir.as_os_str().is_empty() => {
                normalize_windows_path(exe).starts_with(dir)
            }
            _ => true,
        };
        if path_ok {
            pids.push(pid.as_u32());
        }
    }
    pids.sort();
    pids.dedup();
    pids
}

/// 收集所有与 Antigravity 安装目录相关的活跃进程（含子进程与 language_server）用于彻底关闭
fn collect_all_antigravity_pids(expected_exe: &Path) -> Vec<u32> {
    let expected_name_lower = expected_exe
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "antigravity.exe".to_string());
    let install_dir_norm = expected_exe.parent().map(normalize_windows_path);

    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing().with_exe(sysinfo::UpdateKind::OnlyIfNotSet),
    );

    let mut pids = Vec::new();
    for (pid, process) in system.processes() {
        let proc_name = process.name().to_string_lossy().to_ascii_lowercase();
        let exe_match = match (&install_dir_norm, process.exe()) {
            (Some(dir), Some(exe)) if !dir.as_os_str().is_empty() => {
                normalize_windows_path(exe).starts_with(dir)
            }
            _ => false,
        };
        if exe_match || proc_name == expected_name_lower {
            pids.push(pid.as_u32());
        }
    }
    pids.sort();
    pids.dedup();
    pids
}

/// 等待 state.vscdb SQLite 写锁完全释放（最长 2s）
fn wait_for_state_db_unlocked(max_wait: Duration) {
    let Ok(db_path) = crate::modules::antigravity_paths::legacy_state_db_path() else {
        return;
    };
    if !db_path.is_file() {
        return;
    }
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if let Ok(conn) = rusqlite::Connection::open(&db_path) {
            let _ = conn.busy_timeout(Duration::from_millis(150));
            if conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok() {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// 优雅并彻底关闭正在运行的 Antigravity 客户端，确保释放 state.vscdb 文件锁
pub fn close_antigravity(timeout_secs: u64) -> Result<(), String> {
    let Some(exe) = resolve_antigravity_exe() else {
        return Ok(());
    };
    let initial_pids = collect_all_antigravity_pids(&exe);
    if initial_pids.is_empty() {
        return Ok(());
    }

    let exe_name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Antigravity.exe");

    crate::modules::logger::log_info(&format!(
        "[Process] 正在关闭 Antigravity 客户端进程 (count={})",
        initial_pids.len()
    ));

    #[cfg(target_os = "windows")]
    {
        // 先尝试正常发送 WM_CLOSE 温和退出
        let _ = Command::new("taskkill")
            .args(["/IM", exe_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    let soft_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < soft_deadline {
        if collect_all_antigravity_pids(&exe).is_empty() {
            wait_for_state_db_unlocked(Duration::from_secs(2));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // 超时仍未退出的子进程或主进程强制终止
    #[cfg(target_os = "windows")]
    {
        let remaining = collect_all_antigravity_pids(&exe);
        for pid in remaining {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
    }

    let hard_deadline = Instant::now() + Duration::from_secs(timeout_secs.max(5));
    while Instant::now() < hard_deadline {
        if collect_all_antigravity_pids(&exe).is_empty() {
            wait_for_state_db_unlocked(Duration::from_secs(2));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    Err("等待 Antigravity 进程完全退出超时，请手动关闭后重试".to_string())
}

/// 启动原版 Antigravity 客户端（不附加任何调试端口参数，完全脱离父进程 stdio 管道，杜绝 EPIPE 弹窗）
pub fn launch_antigravity() -> Result<u32, String> {
    let exe = resolve_antigravity_exe()
        .ok_or_else(|| "未找到 Antigravity.exe，请确认已安装 Antigravity 客户端".to_string())?;

    let spawn_with_flags = |flags: u32| -> std::io::Result<std::process::Child> {
        let mut cmd = Command::new(&exe);
        if let Some(dir) = exe.parent() {
            cmd.current_dir(dir);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(flags);
        cmd.spawn()
    };

    #[cfg(target_os = "windows")]
    let child = spawn_with_flags(
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
    )
    .or_else(|_| spawn_with_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP))
    .map_err(|e| format!("启动 Antigravity 失败 ({}): {}", exe.display(), e))?;

    #[cfg(not(target_os = "windows"))]
    let child = spawn_with_flags(0)
        .map_err(|e| format!("启动 Antigravity 失败 ({}): {}", exe.display(), e))?;

    let pid = child.id();
    crate::modules::logger::log_info(&format!("[Process] 已启动原版 Antigravity 客户端: pid={}", pid));
    Ok(pid)
}

/// 启动期串行统一维护快捷方式：按需同步跟随启动，并自动剥离旧版本残留的调试端口参数
#[cfg(target_os = "windows")]
pub fn sync_startup_shortcuts(follow_launch: bool) {
    if follow_launch {
        if let Err(err) = sync_desktop_follow_launch_shortcut(true) {
            crate::modules::logger::log_warn(&format!(
                "[Process] 同步桌面跟随启动快捷方式失败: {}",
                err
            ));
        }
    }
    if let Err(err) = strip_legacy_debug_args_from_shortcuts() {
        crate::modules::logger::log_warn(&format!(
            "[Process] 清理历史 Antigravity 快捷方式残留调试参数失败: {}",
            err
        ));
    }
}

#[cfg(not(target_os = "windows"))]
pub fn sync_startup_shortcuts(_follow_launch: bool) {}

/// 剥离 Windows 桌面、开始菜单与任务栏 Antigravity 快捷方式中旧版残留的远程调试参数
#[cfg(target_os = "windows")]
pub fn strip_legacy_debug_args_from_shortcuts() -> Result<usize, String> {
    let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
$dirs = @(
  [Environment]::GetFolderPath('Desktop'),
  [Environment]::GetFolderPath('StartMenu'),
  (Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar')
) | Where-Object { $_ -and (Test-Path -LiteralPath $_) } | Select-Object -Unique
$shell = New-Object -ComObject WScript.Shell
$updated = 0
foreach ($d in $dirs) {
  foreach ($f in Get-ChildItem -LiteralPath $d -Recurse -Filter *.lnk -ErrorAction SilentlyContinue) {
    try {
      $lnk = $shell.CreateShortcut($f.FullName)
      if ($lnk.TargetPath -and (Split-Path -Leaf $lnk.TargetPath) -ieq 'Antigravity.exe') {
        $argsText = [string]$lnk.Arguments
        $cleaned = ($argsText -replace '(^|\s)--remote-debugging-port(=\S*)?(?=\s|$)', ' ')
        $cleaned = ($cleaned -replace '(^|\s)--remote-debugging-address(=\S*)?(?=\s|$)', ' ')
        $cleaned = ($cleaned -replace '\s+', ' ').Trim()
        if ($cleaned -ne $argsText.Trim()) {
          $lnk.Arguments = $cleaned
          $lnk.Save()
          $updated++
        }
      }
    } catch {}
  }
}
Write-Output $updated
"#;

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("清理 Antigravity 快捷方式失败: {}", e))?;

    let count = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<usize>()
        .unwrap_or(0);
    if count > 0 {
        crate::modules::logger::log_info(&format!(
            "[Process] 已自愈清理 {} 个 Antigravity 快捷方式的历史调试参数",
            count
        ));
    }
    Ok(count)
}

/// 同步桌面 Antigravity 快捷方式以实现“跟随 Antigravity 启动”（还原时零附加参数）
pub fn sync_desktop_follow_launch_shortcut(enable: bool) -> Result<(), String> {
    let antigravity_exe = resolve_antigravity_exe()
        .ok_or_else(|| "未找到 Antigravity.exe，请确认已安装 Antigravity 客户端".to_string())?;
    let agykit_exe = std::env::current_exe()
        .map_err(|e| format!("无法获取当前 AgyKit 可执行文件路径: {}", e))?;

    let antigravity_dir = antigravity_exe
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let esc = |s: &str| s.replace('\'', "''");
    let ag_path = esc(&antigravity_exe.to_string_lossy());
    let ag_dir = esc(&antigravity_dir);
    let kit_path = esc(&agykit_exe.to_string_lossy());
    let mode = if enable { "enable" } else { "disable" };

    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$mode = '{mode}'
$agPath = '{ag_path}'
$agDir = '{ag_dir}'
$kitPath = '{kit_path}'
$desktop = [Environment]::GetFolderPath('Desktop')
if (-not $desktop -or -not (Test-Path -LiteralPath $desktop)) {{
  throw '无法定位用户桌面目录'
}}
$shell = New-Object -ComObject WScript.Shell
$matched = New-Object System.Collections.Generic.List[string]
foreach ($f in Get-ChildItem -LiteralPath $desktop -Filter *.lnk -ErrorAction SilentlyContinue) {{
  try {{
    $lnk = $shell.CreateShortcut($f.FullName)
    $targetLeaf = if ($lnk.TargetPath) {{ Split-Path -Leaf $lnk.TargetPath }} else {{ '' }}
    $argsStr = [string]$lnk.Arguments
    if ($targetLeaf -ieq 'Antigravity.exe' -or $argsStr -match '(^|\s)--launch-antigravity(\s|$)' -or $f.BaseName -ieq 'Antigravity') {{
      $matched.Add($f.FullName)
    }}
  }} catch {{}}
}}
if ($mode -eq 'enable') {{
  if ($matched.Count -eq 0) {{
    $matched.Add((Join-Path $desktop 'Antigravity.lnk'))
  }}
  foreach ($lnkPath in $matched) {{
    $lnk = $shell.CreateShortcut($lnkPath)
    $lnk.TargetPath = $kitPath
    $lnk.Arguments = '--launch-antigravity'
    $lnk.WorkingDirectory = $agDir
    $lnk.IconLocation = "$agPath,0"
    $lnk.Description = 'Antigravity'
    $lnk.Save()
  }}
}} else {{
  foreach ($lnkPath in $matched) {{
    try {{
      $lnk = $shell.CreateShortcut($lnkPath)
      $argsStr = [string]$lnk.Arguments
      if ($argsStr -match '(^|\s)--launch-antigravity(\s|$)') {{
        $lnk.TargetPath = $agPath
        $lnk.Arguments = ''
        $lnk.WorkingDirectory = $agDir
        $lnk.IconLocation = "$agPath,0"
        $lnk.Description = 'Antigravity'
        $lnk.Save()
      }}
    }} catch {{}}
  }}
}}
"#
    );

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("更新桌面快捷方式失败: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "更新桌面 Antigravity 快捷方式失败".to_string()
        } else {
            format!("更新桌面快捷方式失败: {}", stderr)
        });
    }

    crate::modules::logger::log_info(&format!(
        "[Process] 已同步桌面跟随启动快捷方式 (mode={})",
        mode
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_component_boundary_prevents_sibling_prefix_false_match() {
        let dir = normalize_windows_path(Path::new(r"C:\Users\Test\Programs\antigravity"));
        let child = normalize_windows_path(Path::new(
            r"C:\Users\Test\Programs\antigravity\resources\language_server.exe",
        ));
        let sibling = normalize_windows_path(Path::new(
            r"C:\Users\Test\Programs\antigravity-backup\tool.exe",
        ));
        assert!(child.starts_with(&dir));
        assert!(!sibling.starts_with(&dir));
    }

    #[test]
    fn sub_and_sidecar_cmd_filter_catches_register_loader_and_main_mjs() {
        assert!(is_antigravity_sub_or_sidecar_cmd(
            "antigravity.exe --import=file:///register_loader.js main.mjs"
        ));
        assert!(!is_antigravity_sub_or_sidecar_cmd(
            "antigravity.exe --remote-debugging-port=0"
        ));
    }
}
