//! Windows 单实例锁与 Named Pipe 跨进程命令行转发
//!
//! 特点：
//! - 使用会话隔离的命名管道（包含当前会话 ID）并启用 `PIPE_REJECT_REMOTE_CLIENTS`，拒绝跨会话/远程访问；
//! - 每次连接在独立短生命周期线程中读取并设置上限保护，防止单异常连接阻塞 DoS；
//! - `SingleInstanceGuard::drop` 优雅停止监听线程，避免退出期竞态。

use crate::events::{self, AppEvent};
use crate::modules::{agy_command, logger};

pub const LAUNCH_ANTIGRAVITY_ARG: &str = "--launch-antigravity";

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::ffi::OsStr;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{ReadFile, PIPE_ACCESS_INBOUND};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PeekNamedPipe,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
        PIPE_WAIT,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId, OpenMutexW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

    const MUTEX_NAME: &str = "Local\\AgyKit_SingleInstance_Mutex";
    const MUTEX_SYNCHRONIZE: u32 = 0x0010_0000;
    const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
    const MAX_CONCURRENT_PIPE_READERS: usize = 8;
    static ACTIVE_PIPE_READERS: AtomicUsize = AtomicUsize::new(0);

    struct PipeReaderSlot;

    impl PipeReaderSlot {
        fn try_acquire() -> Option<Self> {
            let mut cur = ACTIVE_PIPE_READERS.load(Ordering::Acquire);
            while cur < MAX_CONCURRENT_PIPE_READERS {
                match ACTIVE_PIPE_READERS.compare_exchange_weak(
                    cur,
                    cur + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return Some(Self),
                    Err(actual) => cur = actual,
                }
            }
            None
        }
    }

    impl Drop for PipeReaderSlot {
        fn drop(&mut self) {
            ACTIVE_PIPE_READERS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn session_pipe_name() -> String {
        let mut session_id: u32 = 0;
        unsafe {
            let pid = GetCurrentProcessId();
            let _ = ProcessIdToSessionId(pid, &mut session_id);
        }
        format!(r"\\.\pipe\AgyKit_SingleInstance_Pipe_S{}", session_id)
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub struct SingleInstanceGuard {
        handle: HANDLE,
        stop_flag: Arc<AtomicBool>,
        pipe_name: String,
    }

    unsafe impl Send for SingleInstanceGuard {}
    unsafe impl Sync for SingleInstanceGuard {}

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::SeqCst);
            // 主动触发一次空连接以唤醒阻塞在 ConnectNamedPipe 的监听线程
            let _ = std::fs::OpenOptions::new().write(true).open(&self.pipe_name);
            if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    /// 尝试获取单实例锁：
    /// - `Ok(Some(guard))`：本进程为首个实例，后台自动启动管道监听
    /// - `Ok(None)`：已有实例运行，已将本进程参数转发给已有实例，调用方应直接退出
    pub fn acquire_or_forward(args: &[String]) -> Result<Option<SingleInstanceGuard>, String> {
        let wide = to_wide(MUTEX_NAME);
        let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
        // 必须紧跟 CreateMutexW 立即读取 GetLastError，严禁在中间穿插其他 Win32 调用
        let already_exists = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
        if handle.is_null() {
            return Err("创建单实例互斥锁失败".to_string());
        }
        let pipe_name = session_pipe_name();
        if already_exists {
            let needs_foreground = agy_command::parse_switch_account_arg(args).is_none()
                && !args.iter().any(|arg| arg == LAUNCH_ANTIGRAVITY_ARG);
            unsafe {
                CloseHandle(handle);
                // 仅在需要唤醒主窗口时才放宽前台权限，后台切号/跟随启动不放宽
                if needs_foreground {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                }
            }
            if let Err(err) = forward_args_to_existing(&pipe_name, args) {
                logger::log_warn(&format!("[SingleInstance] 转发参数给已有实例失败: {}", err));
            }
            return Ok(None);
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        start_pipe_server(pipe_name.clone(), stop_flag.clone());
        Ok(Some(SingleInstanceGuard {
            handle,
            stop_flag,
            pipe_name,
        }))
    }

    /// 只读探测当前会话中 AgyKit 守护进程单实例互斥锁是否存活（进程崩溃或退出后内核立即释放）
    pub fn is_daemon_instance_running() -> bool {
        let wide = to_wide(MUTEX_NAME);
        let handle = unsafe { OpenMutexW(MUTEX_SYNCHRONIZE, 0, wide.as_ptr()) };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(handle);
            }
            true
        } else {
            false
        }
    }

    fn forward_args_to_existing(pipe_name: &str, args: &[String]) -> Result<(), String> {
        let payload = serde_json::to_vec(args).map_err(|e| format!("序列化参数失败: {}", e))?;
        for _ in 0..12 {
            if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(pipe_name) {
                file.write_all(&payload)
                    .map_err(|e| format!("写入命名管道失败: {}", e))?;
                let _ = file.flush();
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        Err("连接已有实例命名管道超时".to_string())
    }

    fn handle_pipe_client(pipe_raw: usize) {
        let pipe = pipe_raw as HANDLE;
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut avail: u32 = 0;
            let peek_ok = unsafe {
                PeekNamedPipe(
                    pipe,
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    &mut avail,
                    ptr::null_mut(),
                )
            };
            if peek_ok == 0 {
                break;
            }
            if avail == 0 {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            let to_read = (avail as usize).min(buf.len()) as u32;
            let mut read_bytes: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    pipe,
                    buf.as_mut_ptr(),
                    to_read,
                    &mut read_bytes,
                    ptr::null_mut(),
                )
            };
            if ok == 0 || read_bytes == 0 {
                break;
            }
            data.extend_from_slice(&buf[..read_bytes as usize]);
            if data.len() >= MAX_PAYLOAD_BYTES {
                break;
            }
        }
        if !data.is_empty() {
            if let Ok(args) = serde_json::from_slice::<Vec<String>>(&data) {
                dispatch_forwarded_args(&args);
            }
        }
        unsafe {
            DisconnectNamedPipe(pipe);
            CloseHandle(pipe);
        }
    }

    fn start_pipe_server(pipe_name: String, stop_flag: Arc<AtomicBool>) {
        let _ = std::thread::Builder::new()
            .name("agykit-single-instance".to_string())
            .spawn(move || {
                let wide_pipe = to_wide(&pipe_name);
                let mut consecutive_errs: u32 = 0;
                while !stop_flag.load(Ordering::SeqCst) {
                    let pipe = unsafe {
                        CreateNamedPipeW(
                            wide_pipe.as_ptr(),
                            PIPE_ACCESS_INBOUND,
                            PIPE_TYPE_BYTE
                                | PIPE_READMODE_BYTE
                                | PIPE_WAIT
                                | PIPE_REJECT_REMOTE_CLIENTS,
                            PIPE_UNLIMITED_INSTANCES,
                            0,
                            8192,
                            1000,
                            ptr::null(),
                        )
                    };
                    if pipe == INVALID_HANDLE_VALUE {
                        consecutive_errs = consecutive_errs.saturating_add(1);
                        if consecutive_errs == 1 || consecutive_errs.is_multiple_of(20) {
                            logger::log_warn(&format!(
                                "[SingleInstance] 创建命名管道失败 (第 {} 次): err={}",
                                consecutive_errs,
                                unsafe { GetLastError() }
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    consecutive_errs = 0;

                    let connected = unsafe {
                        let ok = ConnectNamedPipe(pipe, ptr::null_mut());
                        ok != 0 || GetLastError() == ERROR_PIPE_CONNECTED
                    };

                    if stop_flag.load(Ordering::SeqCst) {
                        unsafe {
                            DisconnectNamedPipe(pipe);
                            CloseHandle(pipe);
                        }
                        break;
                    }

                    if connected {
                        let pipe_raw = pipe as usize;
                        // 受上限保护的短生命周期线程读数据，防止异常连接耗尽线程或阻塞主监听循环
                        if let Some(slot) = PipeReaderSlot::try_acquire() {
                            if std::thread::Builder::new()
                                .name("agykit-pipe-read".to_string())
                                .spawn(move || {
                                    let _slot = slot;
                                    handle_pipe_client(pipe_raw);
                                })
                                .is_err()
                            {
                                unsafe {
                                    DisconnectNamedPipe(pipe);
                                    CloseHandle(pipe);
                                }
                            }
                        } else {
                            logger::log_warn("[SingleInstance] 命名管道并发连接已达上限，拒绝多余连接");
                            unsafe {
                                DisconnectNamedPipe(pipe);
                                CloseHandle(pipe);
                            }
                        }
                    } else {
                        unsafe {
                            CloseHandle(pipe);
                        }
                    }
                }
            });
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    pub struct SingleInstanceGuard;
    pub fn acquire_or_forward(_args: &[String]) -> Result<Option<SingleInstanceGuard>, String> {
        Ok(Some(SingleInstanceGuard))
    }
    pub fn is_daemon_instance_running() -> bool {
        false
    }
}

pub use win::{acquire_or_forward, is_daemon_instance_running};

pub fn dispatch_forwarded_args(args: &[String]) {
    if let Some(account_id) = agy_command::parse_switch_account_arg(args) {
        events::emit(AppEvent::SwitchFromCli { account_id });
    } else if args.iter().any(|arg| arg == LAUNCH_ANTIGRAVITY_ARG) {
        events::emit(AppEvent::LaunchAntigravity);
    } else {
        events::emit(AppEvent::ShowMainWindow);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_arg_parsing_matches_cli_contract() {
        let args = vec![
            "AgyKit.exe".to_string(),
            "--switch-account".to_string(),
            "acc_1".to_string(),
        ];
        assert_eq!(
            agy_command::parse_switch_account_arg(&args).as_deref(),
            Some("acc_1")
        );
    }
}
