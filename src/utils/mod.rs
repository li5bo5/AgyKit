pub mod http;
pub mod protobuf;

use std::path::PathBuf;

fn non_empty_env_path(var_name: &str) -> Option<PathBuf> {
    std::env::var_os(var_name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn home_dir() -> Option<PathBuf> {
    #[allow(deprecated)]
    std::env::home_dir().filter(|p| !p.as_os_str().is_empty())
}

pub fn config_dir() -> Option<PathBuf> {
    non_empty_env_path("APPDATA").or_else(|| Some(home_dir()?.join("AppData").join("Roaming")))
}

pub fn data_local_dir() -> Option<PathBuf> {
    non_empty_env_path("LOCALAPPDATA").or_else(|| Some(home_dir()?.join("AppData").join("Local")))
}

pub fn open_external_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("无效的外部链接".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        const OPEN_VERB: [u16; 5] = [b'o' as u16, b'p' as u16, b'e' as u16, b'n' as u16, 0];
        let wide_url: Vec<u16> = OsStr::new(trimmed)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                OPEN_VERB.as_ptr(),
                wide_url.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = ret as isize;
        if code > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW 打开链接失败 (code={})", code))
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err("当前平台不支持打开外部链接".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_dirs_resolve_to_non_empty_paths() {
        assert!(home_dir().is_some());
        assert!(config_dir().is_some());
        assert!(data_local_dir().is_some());
    }

    #[test]
    fn open_external_url_rejects_empty_or_nul_input() {
        assert!(open_external_url("   ").is_err());
        assert!(open_external_url("https://example.com\0bad").is_err());
    }
}
