//! 全局应用事件总线（核心业务引擎与 UI 壳之间的唯一解耦接缝）
//!
//! 内置启动早期事件缓冲队列：在主线程注册处理器前到达的管道/后台事件会暂存，
//! 待注册完成后立刻按顺序冲刷，避免启动竞态丢事件。

use crate::modules::antigravity_capsule::{CapsuleRuntimeStatus, FloatingBarSnapshot};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone)]
pub enum AppEvent {
    /// 账号列表、当前账号或额度已变更，通知界面增量刷新
    AccountsChanged,
    /// Token 用量本地账本已同步更新（仅当主窗口位于「用量统计」页时触发刷新）
    TokenUsageUpdated,
    /// 后台本地服务状态或客户端运行态更新（直接携带后台采集结果，主线程零重复扫描）
    CapsuleStatusChanged(CapsuleRuntimeStatus),
    /// 顶栏悬浮窗实时指标更新（压缩次数、上下文%、Token 速率、当前账号缩写与类别）
    FloatingBarUpdated(FloatingBarSnapshot),
    /// Windows 系统深浅色主题发生变化
    SystemThemeChanged,
    /// 唤醒并聚焦主窗口（来自托盘左键、顶栏悬浮窗面板图标或单实例二次启动）
    ShowMainWindow,
    /// 收到命令行切号指令（来自 `/acc` Hook 转发）
    SwitchFromCli {
        account_id: String,
    },
    /// 收到跟随启动 Antigravity 指令
    LaunchAntigravity,
    /// 请求彻底退出程序
    QuitRequested,
}

pub type EventHandler = Arc<dyn Fn(AppEvent) + Send + Sync>;

struct EventBusState {
    handler: Option<EventHandler>,
    pending: Vec<AppEvent>,
}

static EVENT_BUS: OnceLock<Mutex<EventBusState>> = OnceLock::new();

fn bus() -> &'static Mutex<EventBusState> {
    EVENT_BUS.get_or_init(|| {
        Mutex::new(EventBusState {
            handler: None,
            pending: Vec::new(),
        })
    })
}

/// 注册唯一主事件处理器，并立即冲刷注册前缓存的早期事件
pub fn register_event_handler(handler: EventHandler) {
    let buffered = if let Ok(mut guard) = bus().lock() {
        guard.handler = Some(handler.clone());
        std::mem::take(&mut guard.pending)
    } else {
        Vec::new()
    };

    for event in buffered {
        handler(event);
    }
}

fn is_command_event(event: &AppEvent) -> bool {
    matches!(
        event,
        AppEvent::ShowMainWindow
            | AppEvent::SwitchFromCli { .. }
            | AppEvent::LaunchAntigravity
            | AppEvent::QuitRequested
    )
}

/// 广播应用事件（注册处理器前暂存缓冲，防止启动阶段丢事件）
pub fn emit(event: AppEvent) {
    let handler = match bus().lock() {
        Ok(mut guard) => {
            if let Some(ref cb) = guard.handler {
                cb.clone()
            } else {
                if guard.pending.len() < 64 {
                    guard.pending.push(event);
                } else {
                    eprintln!("[EventBus] 启动早期事件缓冲已满(64)");
                    if is_command_event(&event) {
                        if let Some(pos) = guard.pending.iter().position(|e| !is_command_event(e)) {
                            guard.pending.remove(pos);
                        } else {
                            guard.pending.remove(0);
                        }
                        guard.pending.push(event);
                    }
                }
                return;
            }
        }
        Err(_) => return,
    };

    handler(event);
}
