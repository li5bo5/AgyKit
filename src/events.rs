use crate::modules::antigravity_capsule::{
    AutoSwitchCountdownSnapshot, CapsuleRuntimeStatus, FloatingBarSnapshot,
};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone)]
pub enum AppEvent {
    AccountsChanged,
    TokenUsageUpdated,
    CapsuleStatusChanged(CapsuleRuntimeStatus),
    FloatingBarUpdated(FloatingBarSnapshot),
    SwitchProgressChanged {
        account_id: String,
        stage_text: String,
    },
    /// `Some` 表示自动切号倒计时进行中，`None` 表示已结束或已取消
    AutoSwitchCountdownChanged(Option<AutoSwitchCountdownSnapshot>),
    /// Explorer 重启导致任务栏重建，通知重建系统托盘图标
    TaskbarRecreated,
    SystemThemeChanged,
    ShowMainWindow,
    LaunchAntigravity,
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

/// 注册主事件处理器，并按序冲刷注册前缓存的启动早期事件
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
        AppEvent::ShowMainWindow | AppEvent::LaunchAntigravity | AppEvent::QuitRequested
    )
}

/// 广播事件；处理器未注册前暂存至早期队列（上限 64，满时优先淘汰非指令事件以保留用户指令）
pub fn emit(event: AppEvent) {
    let handler = match bus().lock() {
        Ok(mut guard) => {
            if let Some(ref cb) = guard.handler {
                cb.clone()
            } else {
                if guard.pending.len() < 64 {
                    guard.pending.push(event);
                } else {
                    crate::modules::logger::log_warn("[EventBus] 启动早期事件缓冲已满(64)");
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
