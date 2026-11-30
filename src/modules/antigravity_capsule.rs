//! Antigravity 输入框底栏「实时状态 + 右侧一键换号」胶囊引擎
//!
//! - SQLite 会话库强制只读 (`SQLITE_OPEN_READ_ONLY`) + `.db`/`.db-wal` 文件指纹缓存
//! - 双源模型配额同步（本地 LanguageServer 优先，本地账号缓存兜底）
//! - CDP WebSocket (`127.0.0.1`) 双向通信：`Runtime.evaluate` 增量推送 + `Runtime.addBinding` 接收一键换号/刷新配额/唤醒主窗口

use futures_util::{SinkExt, StreamExt};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use crate::events::{self, AppEvent};
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::Message;

const DECK_JS_TEMPLATE: &str = include_str!("antigravity_capsule_deck.js");
const BINDING_NAME: &str = "__agyKitBridge";

/// 纯内存同源 ConnectRPC 只读配额查询辅助器（零 DOM 节点，严禁篡改请求或转发外部）
const SAME_ORIGIN_RPC_JS: &str = r#"(() => {
  const RPC_VER = 7;
  if (!globalThis.__agyKitFetchTap) {
    const captured = {};
    const origFetch = typeof globalThis.fetch === 'function' ? globalThis.fetch.bind(globalThis) : null;
    if (origFetch) {
      globalThis.fetch = function(input, init) {
        try {
          const rawUrl = typeof input === 'string'
            ? input
            : (input && typeof input.url === 'string' ? input.url : '');
          if (rawUrl) {
            const u = new URL(rawUrl, location.origin);
            if (u.origin === location.origin && (u.pathname.startsWith('/exa.') || u.pathname.startsWith('/product.'))) {
              const grab = (hdrs) => {
                if (!hdrs) return;
                if (typeof hdrs.forEach === 'function') {
                  hdrs.forEach((v, k) => {
                    const kl = String(k || '').toLowerCase();
                    if ((kl === 'x-codeium-csrf-token' || kl === 'x-antigravity-csrf-token' || kl === 'authorization') && v) {
                      captured[kl] = String(v);
                    }
                  });
                } else if (Array.isArray(hdrs)) {
                  for (const pair of hdrs) {
                    if (Array.isArray(pair) && pair.length >= 2) {
                      const kl = String(pair[0] || '').toLowerCase();
                      if ((kl === 'x-codeium-csrf-token' || kl === 'x-antigravity-csrf-token' || kl === 'authorization') && pair[1]) {
                        captured[kl] = String(pair[1]);
                      }
                    }
                  }
                } else if (typeof hdrs === 'object') {
                  for (const [k, v] of Object.entries(hdrs)) {
                    const kl = String(k || '').toLowerCase();
                    if ((kl === 'x-codeium-csrf-token' || kl === 'x-antigravity-csrf-token' || kl === 'authorization') && v) {
                      captured[kl] = String(v);
                    }
                  }
                }
              };
              if (input && typeof input === 'object' && input.headers) grab(input.headers);
              if (init && init.headers) grab(init.headers);
            }
          }
        } catch {}
        return origFetch(input, init);
      };
    }
    globalThis.__agyKitFetchTap = { captured, origFetch };
  }

  if (!globalThis.__agyKitRpc || globalThis.__agyKitRpc.ver !== RPC_VER) {
    const tap = globalThis.__agyKitFetchTap;
    const scanStorageCsrf = () => {
      if (tap.captured['x-codeium-csrf-token']) return tap.captured['x-codeium-csrf-token'];
      if (tap.captured['x-antigravity-csrf-token']) return tap.captured['x-antigravity-csrf-token'];
      for (const store of [globalThis.sessionStorage, globalThis.localStorage]) {
        try {
          if (!store) continue;
          for (let i = 0; i < store.length; i++) {
            const k = store.key(i) || '';
            if (/csrf/i.test(k)) {
              const v = (store.getItem(k) || '').trim();
              if (v && v.length >= 16 && v.length <= 256 && !v.startsWith('{')) {
                return v;
              }
            }
          }
        } catch {}
      }
      return '';
    };

    const callLs = async (methodPath, bodyObj = {}) => {
      if (!tap.origFetch) return { status: 0, ok: false, body: null, err: 'no_fetch' };
      try {
        const headers = {
          'Content-Type': 'application/json',
          'Connect-Protocol-Version': '1',
        };
        const csrf = scanStorageCsrf();
        if (csrf) {
          headers['x-codeium-csrf-token'] = csrf;
          headers['x-antigravity-csrf-token'] = csrf;
        }
        if (tap.captured['authorization']) headers['Authorization'] = tap.captured['authorization'];
        const bodyStr = JSON.stringify(bodyObj || {});
        const doPost = () => tap.origFetch(methodPath, {
          method: 'POST',
          credentials: 'same-origin',
          headers,
          body: bodyStr,
        });
        let res = await doPost();
        if ((res.status === 401 || res.status === 403) && !tap.captured['x-codeium-csrf-token'] && !tap.captured['x-antigravity-csrf-token']) {
          try { window.dispatchEvent(new Event('focus')); } catch {}
          await new Promise((r) => setTimeout(r, 120));
          const retryCsrf = scanStorageCsrf();
          if (retryCsrf) {
            headers['x-codeium-csrf-token'] = retryCsrf;
            headers['x-antigravity-csrf-token'] = retryCsrf;
          }
          if (tap.captured['authorization']) headers['Authorization'] = tap.captured['authorization'];
          res = await doPost();
        }
        let json = null;
        try { json = await res.json(); } catch {}
        return { status: res.status, ok: res.ok, body: json };
      } catch (e) {
        return { status: 0, ok: false, body: null, err: String(e?.message || e || 'rpc_err') };
      }
    };

    globalThis.__agyKitRpc = {
      ver: RPC_VER,
      injectHeaders(hdrs) {
        try {
          if (!hdrs || typeof hdrs !== 'object') return false;
          for (const [k, v] of Object.entries(hdrs)) {
            const kl = String(k || '').toLowerCase();
            if ((kl === 'x-codeium-csrf-token' || kl === 'x-antigravity-csrf-token' || kl === 'authorization') && v) {
              tap.captured[kl] = String(v);
            }
          }
          return true;
        } catch {
          return false;
        }
      },
      async fetchQuotaSummary() {
        const base = '/exa.language_server_pb.LanguageServerService/';
        const [qRes, authRes, userRes, localRes] = await Promise.all([
          callLs(base + 'RetrieveUserQuotaSummary'),
          callLs(base + 'GetAuthStatus'),
          callLs(base + 'GetUserStatus'),
          callLs(base + 'GetLocalUserInfo'),
        ]);
        return {
          quotaHttpStatus: qRes.status,
          quotaSummary: qRes.ok ? qRes.body : null,
          authStatus: authRes.ok ? authRes.body : null,
          userStatus: userRes.ok ? userRes.body : null,
          localUserInfo: localRes.ok ? localRes.body : null,
        };
      },
      async listConversations() {
        const res = await callLs('/product.v1.ConversationService/ListConversations', {
          pageSize: 30,
          includeArchived: false,
        });
        if (!res.ok || !res.body || !Array.isArray(res.body.conversations)) {
          return { ok: false, conversations: [] };
        }
        return {
          ok: true,
          conversations: res.body.conversations.map((c) => ({
            id: String(c?.id || ''),
            runState: String(c?.state?.runState || ''),
            updateTime: String(c?.state?.updateTime || ''),
          })),
        };
      },
      cleanupRpc() {
        try {
          if (globalThis.__agyKitFetchTap?.origFetch) {
            globalThis.fetch = globalThis.__agyKitFetchTap.origFetch;
          }
          delete globalThis.__agyKitFetchTap;
          delete globalThis.__agyKitRpc;
        } catch {}
        return true;
      },
    };
  }
  return true;
})()"#;

/// 无痕屏蔽 Antigravity 模型选择菜单与 View Usage 用量看板底部的 `Upgrade` 升级推广项（带 8.5 秒心跳看门狗，退出完全还原）
const CLEAN_UPGRADE_PROMO_JS: &str = r#"(() => {
  const STYLE_ID = 'agykit-clean-upgrade-style';
  if (globalThis.__agyKitCleanUi) {
    globalThis.__agyKitCleanUi.touch();
    return true;
  }
  if (!document.getElementById(STYLE_ID)) {
    const st = document.createElement('style');
    st.id = STYLE_ID;
    st.textContent = '[data-agykit-hide-upgrade="true"] { display: none !important; }';
    (document.head || document.documentElement).appendChild(st);
  }
  const FORBIDDEN_TEXT = /View Usage|Gemini|Claude|GPT-OSS|Orchestrator/i;
  const isUpgradeBtn = (el) => {
    const txt = (el.textContent || '').trim();
    return /^upgrade(\s+plan|\s+now)?$/i.test(txt);
  };
  const scan = () => {
    const nodes = document.querySelectorAll('button, a, [role="button"], [role="menuitem"]');
    for (const btn of nodes) {
      if (!isUpgradeBtn(btn)) continue;
      if (btn.closest('#agykit-capsule-host')) continue;
      let target = btn;
      for (let depth = 0; depth < 5 && target.parentElement; depth++) {
        const parent = target.parentElement;
        if (parent === document.body || parent === document.documentElement) break;
        const role = (parent.getAttribute('role') || '').toLowerCase();
        if (role === 'menu' || role === 'listbox' || role === 'dialog') break;
        if (parent.hasAttribute('data-radix-popper-content-wrapper')) break;
        const pText = (parent.textContent || '').trim();
        if (FORBIDDEN_TEXT.test(pText)) break;
        const rect = parent.getBoundingClientRect();
        if ((rect.height > 0 && rect.height <= 68) || (rect.height === 0 && pText.length <= 48)) {
          target = parent;
        } else {
          break;
        }
      }
      if (target && target.getAttribute('data-agykit-hide-upgrade') !== 'true') {
        target.setAttribute('data-agykit-hide-upgrade', 'true');
      }
    }
  };
  let rafId = 0;
  const obs = new MutationObserver(() => {
    if (rafId) return;
    rafId = requestAnimationFrame(() => {
      rafId = 0;
      scan();
    });
  });
  obs.observe(document.documentElement, { childList: true, subtree: true });
  scan();

  let lastTouch = Date.now();
  const wd = setInterval(() => {
    if (Date.now() - lastTouch > 8500) {
      globalThis.__agyKitCleanUi?.dispose?.();
    }
  }, 2000);

  globalThis.__agyKitCleanUi = {
    touch() {
      lastTouch = Date.now();
      scan();
    },
    dispose() {
      clearInterval(wd);
      if (rafId) cancelAnimationFrame(rafId);
      obs.disconnect();
      document.getElementById(STYLE_ID)?.remove();
      for (const el of document.querySelectorAll('[data-agykit-hide-upgrade]')) {
        el.removeAttribute('data-agykit-hide-upgrade');
      }
      delete globalThis.__agyKitCleanUi;
    },
  };
  return true;
})()"#;

/// AgyKit 退出时的无条件彻底清理脚本（不校验 owner，清干净任何残留胶囊 DOM、升级屏蔽样式与 fetch 钩子）
const FORCE_UNINSTALL_ALL_JS: &str = r#"(() => {
  try { globalThis.__agyKitDeck?.dispose?.(); } catch {}
  try { document.getElementById('agykit-capsule-host')?.remove(); } catch {}
  try { globalThis.__agyKitCleanUi?.dispose?.(); } catch {}
  try { document.getElementById('agykit-clean-upgrade-style')?.remove(); } catch {}
  try {
    for (const el of document.querySelectorAll('[data-agykit-hide-upgrade]')) {
      el.removeAttribute('data-agykit-hide-upgrade');
    }
  } catch {}
  try { globalThis.__agyKitRpc?.cleanupRpc?.(); } catch {}
  return true;
})()"#;

/// 轻量只读页面态探针（与是否注入底栏胶囊 DOM UI 解耦：支持路由/官方更新按钮/空闲态检测）
const PROBE_PAGE_STATE_JS: &str = r#"(() => {
  const isVisible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.visibility !== 'hidden' && st.display !== 'none' && Number(st.opacity || '1') > 0.05;
  };
  const hasFooter = [...document.querySelectorAll('.agy-composer-footer > div:first-child')].some(isVisible);
  const hasUpdateButton = [...document.querySelectorAll('button, [role="button"]')].some((b) => {
    if (!isVisible(b) || b.disabled) return false;
    const text = (b.textContent || '').trim().toLowerCase();
    return text.includes('restart to update');
  });
  const isRunning = [...document.querySelectorAll('.agy-composer-footer button, button')].some((b) => {
    if (!isVisible(b) || b.disabled) return false;
    const label = `${b.getAttribute('aria-label') || ''} ${b.getAttribute('title') || ''} ${b.getAttribute('data-testid') || ''}`.toLowerCase();
    return /\b(stop|cancel)\b/.test(label) || label.includes('stop-button') || label.includes('cancel-button');
  });
  const editor = [...document.querySelectorAll('[contenteditable="true"][aria-label="Message input"], [contenteditable="true"][role="combobox"], textarea')].find(isVisible);
  const hasInputDraft = Boolean(editor && ((editor.tagName === 'TEXTAREA' ? editor.value : editor.textContent || '').trim().length > 0));
  return {
    path: location.pathname || '',
    search: location.search || '',
    hasFooter,
    hasUpdateButton,
    isRunning,
    hasInputDraft,
  };
})()"#;

/// 触发点击官方右上角蓝色 `Restart to Update →` 按钮
const CLICK_OFFICIAL_UPDATE_JS: &str = r#"(() => {
  const isVisible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.visibility !== 'hidden' && st.display !== 'none' && Number(st.opacity || '1') > 0.05;
  };
  const btn = [...document.querySelectorAll('button, [role="button"]')].find((b) => {
    if (!isVisible(b) || b.disabled) return false;
    const text = (b.textContent || '').trim().toLowerCase();
    return text.includes('restart to update');
  });
  if (!btn) return false;
  btn.click();
  return true;
})()"#;

/// 从本地官方 Antigravity 客户端同源面板直读的实时账号快照（供本机导入与原生客户端登录捕获零云端复用）
#[derive(Debug, Clone, Default)]
pub struct LocalLiveAccountSnapshot {
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub quota: Option<crate::models::QuotaData>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleRuntimeStatus {
    pub enabled: bool,
    pub cdp_connected: bool,
    pub attached_pages: usize,
    pub antigravity_running: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct QuotaBucketView {
    window: String,
    remaining_fraction: f64,
    summary: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct QuotaGroupView {
    display_name: String,
    description: String,
    buckets: Vec<QuotaBucketView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CapsuleAccountItem {
    id: String,
    email: String,
    badge: String,
    badge_verified: bool,
    is_current: bool,
    health_state: String,
    gemini_weekly_pct: Option<i32>,
    gemini_5h_pct: Option<i32>,
    claude_weekly_pct: Option<i32>,
    claude_5h_pct: Option<i32>,
    gemini_tip: String,
    claude_tip: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ConversationSnapshot {
    context_tokens: u64,
    max_context_tokens: u64,
    total_context_tokens: u64,
    compact_count: u32,
    last_tps: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CapsuleSwitchNotice {
    seq: u64,
    ok: bool,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CapsulePayload {
    #[serde(flatten)]
    conv: ConversationSnapshot,
    avg_tps_1h: f64,
    quota_groups: Vec<QuotaGroupView>,
    accounts: Vec<CapsuleAccountItem>,
    switching: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    switch_notice: Option<CapsuleSwitchNotice>,
}

struct RuntimeState {
    cdp_connected: bool,
    attached_pages: usize,
    message: String,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            cdp_connected: false,
            attached_pages: 0,
            message: "等待 Antigravity 启动".to_string(),
        }
    }
}

#[derive(Default)]
struct AutoRotateState {
    last_attempt: Option<Instant>,
    consecutive_failures: u32,
    tripped: bool,
    last_no_candidate_key: Option<(String, String)>,
}

#[derive(Default)]
struct IdleUpdateState {
    idle_since: Option<Instant>,
    last_triggered: Option<Instant>,
}

static STARTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static DISPOSE_REQUESTED: AtomicBool = AtomicBool::new(false);
static NATIVE_LOGIN_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static UPDATE_READY: AtomicBool = AtomicBool::new(false);
static OWNER_TS: OnceLock<u64> = OnceLock::new();
static RUNTIME_STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
static AUTO_ROTATE_STATE: OnceLock<Mutex<AutoRotateState>> = OnceLock::new();
static IDLE_UPDATE_STATE: OnceLock<Mutex<IdleUpdateState>> = OnceLock::new();
static LS_QUOTA_BACKOFF_STATE: OnceLock<Mutex<(String, bool)>> = OnceLock::new();
type LsQuotaCacheEntry = (Instant, String, Vec<QuotaGroupView>);
/// 单条模型生成速率样本：(结束时间戳秒, 生成 token 数, 生成耗时秒)
type SpeedSample = (f64, u64, f64);

/// View Usage 本地同源实时同步周期（活跃消耗期 3 秒；5h=100% 且无新对话变化时降频至 8 秒，零云端流量）
const LS_QUOTA_SYNC_INTERVAL: Duration = Duration::from_secs(3);
const LS_QUOTA_IDLE_BACKOFF_INTERVAL: Duration = Duration::from_secs(8);
/// 自动切号最小冷却间隔（秒）
const AUTO_ROTATE_COOLDOWN: Duration = Duration::from_secs(60);
/// 空闲自动更新需满足的连续空闲时长
const AUTO_UPDATE_IDLE_THRESHOLD: Duration = Duration::from_secs(30);
/// 空闲自动更新触发冷却（避免重复点击）
const AUTO_UPDATE_TRIGGER_COOLDOWN: Duration = Duration::from_secs(600);
/// 切号恢复任务最长存活时间（支持多任务依次续跑，超时自动作废）
const SWITCH_RESUME_TTL: Duration = Duration::from_secs(120);
/// 识别“因额度不够暂停”的时间窗口（5 分钟 = 300 秒）
const QUOTA_PAUSE_WINDOW_SECS: f64 = 300.0;
/// 单个对话自动续跑最长等待时间（避免异常对话阻塞队列）
const PER_CONV_RESUME_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
struct LastActivePage {
    path: String,
    search: String,
    updated_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvResumeReason {
    Running,
    QuotaPaused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResumeStage {
    PendingActivation,
    WaitingAuth,
    NavigatingTarget,
    SendingContinue,
    ReturningFront,
}

#[derive(Debug, Clone)]
struct PendingSwitchResume {
    /// 切号前前台停着的对话路径（最后确保回到此对话，解决空白页）
    return_path: Option<String>,
    return_search: String,
    /// 待自动发送「继续」的受影响对话路径队列（含后台多任务，前台若命中排在队尾）
    resume_queue: Vec<String>,
    /// 当前正在处理的续跑目标路径
    active_target: Option<String>,
    /// 已成功续跑的对话数量
    resumed_count: usize,
    target_email: String,
    created_at: Instant,
    step_started_at: Option<Instant>,
    arrived_at: Option<Instant>,
    stage: ResumeStage,
}

static CONV_CACHE: OnceLock<Mutex<HashMap<String, (String, ConversationSnapshot)>>> =
    OnceLock::new();
static LS_QUOTA_CACHE: OnceLock<Mutex<Option<LsQuotaCacheEntry>>> = OnceLock::new();
type PassiveQuotaPushEntry = (Instant, Vec<serde_json::Value>);
static PASSIVE_LS_QUOTA_PUSH: OnceLock<Mutex<Option<PassiveQuotaPushEntry>>> =
    OnceLock::new();
static LAST_VERIFIED_LS_EMAIL: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static LAST_ACTIVE_PAGE: OnceLock<Mutex<Option<LastActivePage>>> = OnceLock::new();
static ACTIVE_WORKER_REF: OnceLock<Mutex<Option<PageWorkerHandle>>> = OnceLock::new();
static LIVE_PAGE_WORKERS: OnceLock<Mutex<HashMap<String, PageWorkerHandle>>> = OnceLock::new();
static PENDING_SWITCH_RESUME: OnceLock<Mutex<Option<PendingSwitchResume>>> = OnceLock::new();
type TpsDbCacheMap = HashMap<PathBuf, (String, Vec<SpeedSample>)>;

static GLOBAL_TPS_DB_CACHE: OnceLock<Mutex<TpsDbCacheMap>> = OnceLock::new();
static GLOBAL_TPS_1H_CACHE: OnceLock<Mutex<Option<(Instant, f64)>>> = OnceLock::new();
static CAPSULE_WAKE_NOTIFY: OnceLock<Notify> = OnceLock::new();
static SHUTDOWN_DONE_GATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
static NEXT_NOTICE_SEQ: AtomicU64 = AtomicU64::new(1);
static SWITCH_NOTICE_STATE: OnceLock<Mutex<Option<(Instant, Duration, CapsuleSwitchNotice)>>> =
    OnceLock::new();

const PROBE_ACTIVE_ROUTE_JS: &str = r#"(() => ({
  pathname: location.pathname || '',
  search: location.search || '',
}))()"#;

const AUTO_RESUME_SEND_JS: &str = r#"(async () => {
  const isVisible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.visibility !== 'hidden' && st.display !== 'none' && Number(st.opacity || '1') > 0.05;
  };
  const stopBtn = [...document.querySelectorAll('.agy-composer-footer button, button')].find((b) => {
    if (!isVisible(b) || b.disabled) return false;
    const label = `${b.getAttribute('aria-label') || ''} ${b.getAttribute('title') || ''} ${b.getAttribute('data-testid') || ''}`.toLowerCase();
    return /\b(stop|cancel)\b/.test(label) || label.includes('stop-button') || label.includes('cancel-button');
  });
  if (stopBtn) return 'already_running';

  const editor = [...document.querySelectorAll('[contenteditable="true"][aria-label="Message input"], [contenteditable="true"][role="combobox"], textarea')].find(isVisible);
  if (!editor) return 'no_editor';
  const existing = (editor.tagName === 'TEXTAREA' ? editor.value : editor.textContent || '').trim();
  if (existing.length > 0) return 'has_draft';

  editor.focus();
  if (editor.tagName === 'TEXTAREA') {
    const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set;
    if (setter) setter.call(editor, '继续');
    else editor.value = '继续';
    editor.dispatchEvent(new Event('input', { bubbles: true }));
  } else {
    try {
      const sel = window.getSelection();
      const range = document.createRange();
      range.selectNodeContents(editor);
      range.collapse(false);
      sel?.removeAllRanges();
      sel?.addRange(range);
      document.execCommand('insertText', false, '继续');
    } catch {
      editor.textContent = '继续';
      editor.dispatchEvent(new InputEvent('input', { bubbles: true, data: '继续', inputType: 'insertText' }));
    }
  }

  await new Promise((r) => setTimeout(r, 150));
  const sendBtn = [...document.querySelectorAll('button[data-testid="send-button"], button[aria-label="Send message"]')].find(isVisible);
  if (sendBtn && !sendBtn.disabled) {
    sendBtn.click();
    return 'sent';
  }
  editor.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true }));
  return 'sent';
})()"#;

fn extract_conv_id_from_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    let rest = trimmed.strip_prefix("/c/")?;
    let id = rest.split('/').next()?.trim();
    if id.len() == 36
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        Some(id.to_string())
    } else {
        None
    }
}

fn normalize_conv_path_from_hint(hint: &str) -> Option<(String, String)> {
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(id) = extract_conv_id_from_path(trimmed) {
        return Some((format!("/c/{}", id), id));
    }
    if trimmed.len() == 36
        && trimmed
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return Some((format!("/c/{}", trimmed), trimmed.to_string()));
    }
    None
}

/// 判断 `step_type = 14`（用户输入）是否为刚发出的 `/acc`（或历史 `/account`）切号指令
fn payload_is_slash_account_command(payload: &[u8]) -> bool {
    let text = String::from_utf8_lossy(payload).to_ascii_lowercase();
    for cmd in ["/acc", "/account"] {
        let mut rest = text.as_str();
        while let Some(pos) = rest.find(cmd) {
            let before_ok = pos == 0
                || rest.as_bytes()[pos - 1].is_ascii_whitespace()
                || matches!(rest.as_bytes()[pos - 1], b'>' | b'"' | b'\'' | 0..=31);
            let after_idx = pos + cmd.len();
            let after_ok = after_idx >= rest.len()
                || rest.as_bytes()[after_idx].is_ascii_whitespace()
                || matches!(rest.as_bytes()[after_idx], b'<' | b'"' | b'\'' | 0..=31);
            if before_ok && after_ok {
                return true;
            }
            rest = &rest[after_idx..];
        }
    }
    false
}

/// 判断 `step_type = 17`（系统终止/错误步）是否为额度不足暂停
fn payload_indicates_quota_exhausted(payload: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(payload).to_ascii_lowercase();
    lower.contains("individual quota reached")
        || lower.contains("quota reached")
        || lower.contains("resource_exhausted")
        || lower.contains("model quota")
        || lower.contains("out of quota")
        || lower.contains("rate limit")
}

/// 精准判定单个对话的续跑原因：
/// - 若最新步 `status ∈ {1, 2, 8}`（排队 / 执行中 / 流式生成）→ `Running`
/// - 否则从末尾向上跳过刚发出的 `/account` 命令（`step_type = 14`）及系统注入消息（`step_type = 101`），
///   当且仅当第一条有效业务步为 `step_type = 17` 且 `step_payload` 命中额度耗尽标记 → `QuotaPaused`
/// - 其余（正常结束 `step_type = 15`、普通工具错误 `step_type = 132/status = 7` 等）均返回 `None`
fn inspect_conversation_resume_reason(conn: &Connection) -> Option<ConvResumeReason> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT step_type, status, step_payload FROM steps ORDER BY idx DESC LIMIT 12",
    ) else {
        return None;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0).unwrap_or(0),
            row.get::<_, i64>(1).unwrap_or(0),
            row.get::<_, Option<Vec<u8>>>(2).unwrap_or(None).unwrap_or_default(),
        ))
    }) else {
        return None;
    };

    let steps: Vec<(i64, i64, Vec<u8>)> = rows.flatten().collect();
    let (_, latest_status, _) = steps.first()?;
    if matches!(*latest_status, 1 | 2 | 8) {
        return Some(ConvResumeReason::Running);
    }

    for (step_type, _status, payload) in steps {
        if step_type == 101 {
            continue;
        }
        if step_type == 14 && payload_is_slash_account_command(&payload) {
            continue;
        }
        if step_type == 17 {
            let txt = String::from_utf8_lossy(&payload);
            if txt.contains("正在重启 Antigravity 并切换至")
                || txt.contains("AgyKit 账号列表")
            {
                continue;
            }
            if payload_indicates_quota_exhausted(&payload) {
                return Some(ConvResumeReason::QuotaPaused);
            }
        }
        return None;
    }
    None
}

fn inspect_conv_db_within_window(conv_id: &str, window_secs: f64) -> Option<ConvResumeReason> {
    let db_path = resolve_conversation_db(conv_id)?;
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mtime_sec = db_latest_mtime_sec(&db_path);
    let within_window = now_sec - mtime_sec <= window_secs;

    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));

    match inspect_conversation_resume_reason(&conn) {
        Some(ConvResumeReason::Running) => Some(ConvResumeReason::Running),
        Some(ConvResumeReason::QuotaPaused) if within_window => Some(ConvResumeReason::QuotaPaused),
        _ => None,
    }
}

fn record_last_active_page(path: &str, search: &str) {
    let cell = LAST_ACTIVE_PAGE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some(LastActivePage {
            path: path.to_string(),
            search: search.to_string(),
            updated_at: Instant::now(),
        });
    }
}

fn build_ordered_resume_queue(candidates: Vec<String>, return_path: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut front_included = false;
    for path in candidates {
        if out.iter().any(|existing| existing == &path) {
            continue;
        }
        if return_path.is_some_and(|rp| rp == path) {
            front_included = true;
            continue;
        }
        out.push(path);
    }
    // 若前台原对话也在续跑队列中，排在队尾，续跑完直接停在用户眼前无需二次切回
    if front_included {
        if let Some(rp) = return_path {
            out.push(rp.to_string());
        }
    }
    out
}

/// 切号关闭 Antigravity 前捕获前台路径与全部受影响对话（正在运行的后台/前台任务 + 近 5 分钟因额度不够暂停的对话）
pub async fn prepare_switch_resume_before_close(
    resume_conv_hint: Option<&str>,
    target_email: &str,
) {
    let active_worker = ACTIVE_WORKER_REF
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone());

    let mut probed_path = String::new();
    let mut probed_search = String::new();
    let mut ls_convs: Vec<(String, String, String)> = Vec::new();

    if let Some(worker) = active_worker {
        if !worker.closed.load(Ordering::SeqCst) {
            if let Some(val) = cdp_eval(&worker, PROBE_ACTIVE_ROUTE_JS).await {
                probed_path = val
                    .get("pathname")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                probed_search = val
                    .get("search")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            let _ = cdp_eval(&worker, SAME_ORIGIN_RPC_JS).await;
            if let Some(list_val) = cdp_eval_async_with_timeout(
                &worker,
                "globalThis.__agyKitRpc.listConversations()",
                Duration::from_secs(3),
            )
            .await
            {
                if list_val.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                    if let Some(arr) = list_val.get("conversations").and_then(|v| v.as_array()) {
                        for item in arr {
                            let id = item
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let run_state = item
                                .get("runState")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let update_time = item
                                .get("updateTime")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if !id.is_empty() {
                                ls_convs.push((id, run_state, update_time));
                            }
                        }
                    }
                }
            }
        }
    }

    let cached_page = LAST_ACTIVE_PAGE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| {
            g.as_ref()
                .filter(|p| p.updated_at.elapsed() < Duration::from_secs(60))
                .cloned()
        });

    let front_resolved = extract_conv_id_from_path(&probed_path)
        .map(|id| (format!("/c/{}", id), id, probed_search.clone()))
        .or_else(|| {
            cached_page.as_ref().and_then(|p| {
                extract_conv_id_from_path(&p.path)
                    .map(|id| (format!("/c/{}", id), id, p.search.clone()))
            })
        })
        .or_else(|| {
            resume_conv_hint
                .and_then(normalize_conv_path_from_hint)
                .map(|(p, id)| {
                    let search = if !probed_search.is_empty() {
                        probed_search.clone()
                    } else {
                        cached_page
                            .as_ref()
                            .map(|c| c.search.clone())
                            .unwrap_or_default()
                    };
                    (p, id, search)
                })
        });

    let return_path = front_resolved.as_ref().map(|(p, _, _)| p.clone());
    let return_search = front_resolved
        .as_ref()
        .map(|(_, _, s)| s.clone())
        .unwrap_or_default();
    let front_conv_id = front_resolved.as_ref().map(|(_, id, _)| id.clone());
    let hint_conv_id = resume_conv_hint
        .and_then(normalize_conv_path_from_hint)
        .map(|(_, id)| id);

    let auto_resume_enabled = crate::modules::config::get_user_config().auto_resume_after_switch;
    let resume_candidates: Vec<(String, &'static str)> = if auto_resume_enabled {
        let ls_convs_owned = ls_convs;
        let front_id_owned = front_conv_id.clone();
        let hint_id_owned = hint_conv_id.clone();
        tokio::task::spawn_blocking(move || {
            let now_ts = chrono::Utc::now().timestamp() as f64;
            let mut hits: Vec<(String, &'static str)> = Vec::new();
            let mut seen_ids: HashSet<String> = HashSet::new();

            if !ls_convs_owned.is_empty() {
                for (id, run_state, update_time) in ls_convs_owned {
                    if !seen_ids.insert(id.clone()) {
                        continue;
                    }
                    if run_state == "RUN_STATE_RUNNING" {
                        hits.push((format!("/c/{}", id), "running_rpc"));
                        continue;
                    }
                    let rpc_recent = chrono::DateTime::parse_from_rfc3339(&update_time)
                        .ok()
                        .is_some_and(|dt| now_ts - (dt.timestamp() as f64) <= QUOTA_PAUSE_WINDOW_SECS);
                    if !rpc_recent {
                        // 即便 updateTime 旧，仍允许 db mtime 在 5 分钟内的文件兜底（以防 RPC 延迟）
                        let db_recent = resolve_conversation_db(&id).is_some_and(|p| {
                            let now_sec = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs_f64();
                            now_sec - db_latest_mtime_sec(&p) <= QUOTA_PAUSE_WINDOW_SECS
                        });
                        if !db_recent {
                            continue;
                        }
                    }
                    match inspect_conv_db_within_window(&id, QUOTA_PAUSE_WINDOW_SECS) {
                        Some(ConvResumeReason::Running) => {
                            hits.push((format!("/c/{}", id), "running_db"));
                        }
                        Some(ConvResumeReason::QuotaPaused) => {
                            hits.push((format!("/c/{}", id), "quota_paused_5m"));
                        }
                        None => {}
                    }
                }
            } else {
                // 若 ListConversations 不可用，仅检查前台与 Hook 提示的对话，避免误扫子代理库
                for id in [front_id_owned, hint_id_owned].into_iter().flatten() {
                    if !seen_ids.insert(id.clone()) {
                        continue;
                    }
                    match inspect_conv_db_within_window(&id, QUOTA_PAUSE_WINDOW_SECS) {
                        Some(ConvResumeReason::Running) => {
                            hits.push((format!("/c/{}", id), "running_db_fallback"));
                        }
                        Some(ConvResumeReason::QuotaPaused) => {
                            hits.push((format!("/c/{}", id), "quota_paused_5m_fallback"));
                        }
                        None => {}
                    }
                }
            }
            hits
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    let resume_queue = build_ordered_resume_queue(
        resume_candidates.iter().map(|(p, _)| p.clone()).collect(),
        return_path.as_deref(),
    );

    if return_path.is_none() && resume_queue.is_empty() {
        clear_pending_switch_resume();
        return;
    }

    crate::modules::logger::log_info(&format!(
        "[SwitchResume] 已捕获切号现场: return_path={:?}, target={}, auto_resume_cfg={}, queue={:?}",
        return_path, target_email, auto_resume_enabled, resume_candidates
    ));

    let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some(PendingSwitchResume {
            return_path,
            return_search,
            resume_queue,
            active_target: None,
            resumed_count: 0,
            target_email: target_email.trim().to_string(),
            created_at: Instant::now(),
            step_started_at: None,
            arrived_at: None,
            stage: ResumeStage::PendingActivation,
        });
    }
}

pub fn activate_pending_switch_resume() {
    let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        if let Some(plan) = guard.as_mut() {
            plan.stage = ResumeStage::WaitingAuth;
            plan.created_at = Instant::now();
            plan.step_started_at = None;
            plan.arrived_at = None;
            plan.active_target = None;
            plan.resumed_count = 0;
        }
    }
    wake_capsule_now();
}

pub fn clear_pending_switch_resume() {
    let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = None;
    }
}

async fn trigger_page_navigation(
    worker: &PageWorkerHandle,
    target_path: &str,
    target_search: &str,
    allow_hard_assign: bool,
) {
    let conv_path_json =
        serde_json::to_string(target_path).unwrap_or_else(|_| "\"\"".to_string());
    let search_json =
        serde_json::to_string(target_search).unwrap_or_else(|_| "\"\"".to_string());
    let nav_expr = format!(
        r#"(() => {{
          const targetPath = {conv_path_json};
          const targetSearch = {search_json};
          if (location.pathname === targetPath) return 'arrived';
          const link = [...document.querySelectorAll('a[href]')].find((a) => {{
            const href = a.getAttribute('href') || '';
            return href === targetPath || href.startsWith(targetPath + '?');
          }});
          if (link) {{
            link.click();
            return 'clicked_link';
          }}
          if ({allow_hard_assign}) {{
            location.assign(location.origin + targetPath + targetSearch);
            return 'assigned';
          }}
          return 'waiting_link';
        }})()"#
    );
    if let Some(res) = cdp_eval(worker, &nav_expr).await {
        let state_str = res.as_str().unwrap_or("");
        if state_str == "clicked_link" || state_str == "assigned" {
            crate::modules::logger::log_info(&format!(
                "[SwitchResume] 已导航至目标对话: path={}, via={}",
                target_path, state_str
            ));
        }
    }
}

fn advance_to_next_resume_target(plan: &mut PendingSwitchResume) -> bool {
    if !plan.resume_queue.is_empty() {
        let next = plan.resume_queue.remove(0);
        plan.active_target = Some(next);
        plan.stage = ResumeStage::NavigatingTarget;
        plan.step_started_at = Some(Instant::now());
        plan.arrived_at = None;
        false
    } else if plan.return_path.is_some() {
        plan.active_target = None;
        plan.stage = ResumeStage::ReturningFront;
        plan.step_started_at = Some(Instant::now());
        plan.arrived_at = None;
        false
    } else {
        true
    }
}

fn finish_switch_resume_notice(resumed_count: usize, returned_front: bool) {
    if resumed_count > 1 {
        publish_switch_notice(true, format!("已切号并自动继续 {} 个任务", resumed_count));
    } else if resumed_count == 1 {
        publish_switch_notice(true, "已切号并自动继续任务");
    } else if returned_front {
        publish_switch_notice(true, "已切号并回到原对话");
    }
}

async fn advance_pending_switch_resume(
    worker: &PageWorkerHandle,
    page_path: &str,
    has_footer: bool,
) {
    let plan = {
        let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
        let Ok(mut guard) = cell.lock() else {
            return;
        };
        let Some(p) = guard.as_ref() else {
            return;
        };
        if p.stage == ResumeStage::PendingActivation {
            return;
        }
        if p.created_at.elapsed() > SWITCH_RESUME_TTL {
            crate::modules::logger::log_warn("[SwitchResume] 切号恢复任务超时，已自动清理");
            let count = p.resumed_count;
            *guard = None;
            if count > 0 {
                finish_switch_resume_notice(count, false);
            }
            return;
        }
        p.clone()
    };

    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0 {
        return;
    }

    match plan.stage {
        ResumeStage::PendingActivation => {}
        ResumeStage::WaitingAuth => {
            let auth_ready = get_verified_ls_email()
                .is_some_and(|e| e.eq_ignore_ascii_case(&plan.target_email));
            let auth_timeout_fallback =
                !auth_ready && plan.created_at.elapsed() >= Duration::from_secs(18) && has_footer;
            if !auth_ready && !auth_timeout_fallback {
                return;
            }
            let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
            if let Ok(mut guard) = cell.lock() {
                if let Some(p) = guard.as_mut() {
                    if auth_timeout_fallback {
                        // 超时兜底时清空自动发送队列，仅恢复前台对话
                        p.resume_queue.clear();
                    }
                    if advance_to_next_resume_target(p) {
                        *guard = None;
                    }
                }
            }
        }
        ResumeStage::NavigatingTarget => {
            let Some(target_path) = plan.active_target.as_deref() else {
                clear_pending_switch_resume();
                return;
            };
            if page_path == target_path {
                let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
                if let Ok(mut guard) = cell.lock() {
                    if let Some(p) = guard.as_mut() {
                        p.stage = ResumeStage::SendingContinue;
                        p.arrived_at = Some(Instant::now());
                    }
                }
                return;
            }
            if plan
                .step_started_at
                .is_some_and(|t| t.elapsed() >= PER_CONV_RESUME_TIMEOUT)
            {
                crate::modules::logger::log_warn(&format!(
                    "[SwitchResume] 导航至目标对话超时，跳过: path={}",
                    target_path
                ));
                let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
                if let Ok(mut guard) = cell.lock() {
                    if let Some(p) = guard.as_mut() {
                        if advance_to_next_resume_target(p) {
                            let count = p.resumed_count;
                            *guard = None;
                            finish_switch_resume_notice(count, false);
                        }
                    }
                }
                return;
            }
            let allow_hard_assign = plan
                .step_started_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
            let search = if plan.return_path.as_deref() == Some(target_path) {
                plan.return_search.as_str()
            } else {
                ""
            };
            trigger_page_navigation(worker, target_path, search, allow_hard_assign).await;
        }
        ResumeStage::SendingContinue => {
            let Some(target_path) = plan.active_target.as_deref() else {
                clear_pending_switch_resume();
                return;
            };
            if page_path != target_path {
                // 意外离开目标对话，推进下一个目标
                let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
                if let Ok(mut guard) = cell.lock() {
                    if let Some(p) = guard.as_mut() {
                        if advance_to_next_resume_target(p) {
                            let count = p.resumed_count;
                            *guard = None;
                            finish_switch_resume_notice(count, false);
                        }
                    }
                }
                return;
            }
            let timed_out = plan
                .arrived_at
                .is_some_and(|t| t.elapsed() >= PER_CONV_RESUME_TIMEOUT);
            if timed_out {
                crate::modules::logger::log_warn(&format!(
                    "[SwitchResume] 等待输入框就绪超时，跳过: path={}",
                    target_path
                ));
                let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
                if let Ok(mut guard) = cell.lock() {
                    if let Some(p) = guard.as_mut() {
                        if advance_to_next_resume_target(p) {
                            let count = p.resumed_count;
                            *guard = None;
                            finish_switch_resume_notice(count, false);
                        }
                    }
                }
                return;
            }
            if !has_footer
                || !plan
                    .arrived_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(1000))
            {
                return;
            }

            let outcome = cdp_eval_async_with_timeout(
                worker,
                AUTO_RESUME_SEND_JS,
                Duration::from_secs(4),
            )
            .await
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();

            match outcome.as_str() {
                "sent" | "already_running" | "has_draft" => {
                    let was_sent = outcome == "sent";
                    if was_sent {
                        crate::modules::logger::log_info(&format!(
                            "[SwitchResume] 已自动发送续跑指令: path={}",
                            target_path
                        ));
                    } else {
                        crate::modules::logger::log_info(&format!(
                            "[SwitchResume] 跳过自动发送 ({}): path={}",
                            outcome, target_path
                        ));
                    }
                    let cell = PENDING_SWITCH_RESUME.get_or_init(|| Mutex::new(None));
                    if let Ok(mut guard) = cell.lock() {
                        if let Some(p) = guard.as_mut() {
                            if was_sent {
                                p.resumed_count += 1;
                            }
                            if advance_to_next_resume_target(p) {
                                let count = p.resumed_count;
                                *guard = None;
                                finish_switch_resume_notice(count, false);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        ResumeStage::ReturningFront => {
            let Some(return_path) = plan.return_path.as_deref() else {
                let count = plan.resumed_count;
                clear_pending_switch_resume();
                finish_switch_resume_notice(count, false);
                return;
            };
            if page_path == return_path {
                let count = plan.resumed_count;
                clear_pending_switch_resume();
                finish_switch_resume_notice(count, true);
                return;
            }
            if plan
                .step_started_at
                .is_some_and(|t| t.elapsed() >= PER_CONV_RESUME_TIMEOUT)
            {
                let count = plan.resumed_count;
                clear_pending_switch_resume();
                finish_switch_resume_notice(count, false);
                return;
            }
            let allow_hard_assign = plan
                .step_started_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
            trigger_page_navigation(worker, return_path, &plan.return_search, allow_hard_assign)
                .await;
        }
    }
}

fn capsule_wake_notify() -> &'static Notify {
    CAPSULE_WAKE_NOTIFY.get_or_init(Notify::new)
}

pub fn wake_capsule_now() {
    capsule_wake_notify().notify_one();
}

pub fn publish_switch_notice(ok: bool, text: impl Into<String>) {
    let seq = NEXT_NOTICE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ttl = if ok {
        Duration::from_millis(3500)
    } else {
        Duration::from_millis(4500)
    };
    let notice = CapsuleSwitchNotice {
        seq,
        ok,
        text: text.into(),
    };
    let cell = SWITCH_NOTICE_STATE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((Instant::now(), ttl, notice));
    }
    wake_capsule_now();
}

fn current_switch_notice() -> Option<CapsuleSwitchNotice> {
    let cell = SWITCH_NOTICE_STATE.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = cell.lock() else {
        return None;
    };
    if let Some((created, ttl, notice)) = guard.as_ref() {
        if created.elapsed() < *ttl {
            return Some(notice.clone());
        }
    }
    *guard = None;
    None
}

fn owner_ts() -> u64 {
    *OWNER_TS.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    })
}

fn runtime_state() -> &'static Mutex<RuntimeState> {
    RUNTIME_STATE.get_or_init(|| Mutex::new(RuntimeState::default()))
}

const DAEMON_RUNTIME_STATE_FILE: &str = "daemon_runtime_state.json";
static LAST_PERSISTED_DAEMON_SNAPSHOT: OnceLock<Mutex<Option<(bool, bool)>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRuntimeSnapshot {
    pub cdp_connected: bool,
    pub update_ready: bool,
    pub updated_at: i64,
}

fn daemon_runtime_snapshot_path() -> Result<PathBuf, String> {
    Ok(crate::modules::data_paths::resolve_data_dir()?.join(DAEMON_RUNTIME_STATE_FILE))
}

/// 仅当 `(cdp_connected, update_ready)` 发生变化（或强制退出）时原子写入轻量运行态快照，供 Hook 毫秒级读取
fn persist_daemon_runtime_snapshot(cdp_connected: bool, update_ready: bool, force: bool) {
    let cache = LAST_PERSISTED_DAEMON_SNAPSHOT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cache.lock() {
        if !force && *guard == Some((cdp_connected, update_ready)) {
            return;
        }
        *guard = Some((cdp_connected, update_ready));
    }
    let Ok(path) = daemon_runtime_snapshot_path() else {
        return;
    };
    let snap = DaemonRuntimeSnapshot {
        cdp_connected,
        update_ready,
        updated_at: chrono::Utc::now().timestamp(),
    };
    if let Ok(json) = serde_json::to_string(&snap) {
        let _ = crate::modules::atomic_write::write_string_atomic(&path, &json);
    }
}

/// 读取守护进程最近落盘的轻量运行态快照
pub fn read_daemon_runtime_snapshot() -> Option<DaemonRuntimeSnapshot> {
    let path = daemon_runtime_snapshot_path().ok()?;
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<DaemonRuntimeSnapshot>(&raw).ok()
}

/// 统一格式化四维运行状态（供本地 `/status`/`/statue` Hook 与 Telegram 共用）
pub fn format_four_part_status(
    agykit_running: bool,
    agy_process_running: bool,
    cdp_connected: bool,
    update_ready: bool,
    current_email: Option<&str>,
) -> String {
    let agykit_text = if agykit_running { "运行中" } else { "未运行" };
    let panel_text = if agykit_running && agy_process_running && cdp_connected {
        "已连接"
    } else {
        "未连接"
    };
    let agy_text = if !agy_process_running {
        "未运行"
    } else if agykit_running && cdp_connected && update_ready {
        "待更新"
    } else {
        "运行中"
    };
    let account_text = current_email
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未选择");
    format!(
        "AgyKit状态：{}\n本地面板：{}\nAntigravity状态：{}\n当前账号：{}",
        agykit_text, panel_text, agy_text, account_text
    )
}

/// 采集当前四维状态文本：`in_daemon=true` 用于桌面/Telegram 守护线程直读内存，`false` 用于独立 Hook 子进程跨进程探测
pub fn collect_four_part_status(in_daemon: bool) -> String {
    let agykit_running = if in_daemon {
        true
    } else {
        crate::platform::single_instance::is_daemon_instance_running()
    };
    let agy_process_running = crate::modules::process::is_antigravity_running();
    let (cdp_connected, update_ready) = if in_daemon {
        (get_runtime_status().cdp_connected, is_official_update_ready())
    } else if agykit_running {
        read_daemon_runtime_snapshot()
            .map(|s| (s.cdp_connected, s.update_ready))
            .unwrap_or((false, false))
    } else {
        (false, false)
    };
    let current_email = crate::modules::get_current_account()
        .ok()
        .flatten()
        .map(|a| a.email);
    format_four_part_status(
        agykit_running,
        agy_process_running,
        cdp_connected,
        update_ready,
        current_email.as_deref(),
    )
}

fn set_runtime_state(cdp_connected: bool, attached_pages: usize, message: impl Into<String>) {
    if let Ok(mut st) = runtime_state().lock() {
        st.cdp_connected = cdp_connected;
        st.attached_pages = attached_pages;
        st.message = message.into();
    }
    persist_daemon_runtime_snapshot(cdp_connected, UPDATE_READY.load(Ordering::SeqCst), false);
}

pub fn get_runtime_status() -> CapsuleRuntimeStatus {
    let enabled = crate::modules::config::get_user_config().capsule_enabled;
    let running = crate::modules::process::is_antigravity_running();
    let (cdp_connected, attached_pages, message) = runtime_state()
        .lock()
        .map(|s| (s.cdp_connected, s.attached_pages, s.message.clone()))
        .unwrap_or((false, 0, "状态未知".to_string()));
    CapsuleRuntimeStatus {
        enabled,
        cdp_connected,
        attached_pages,
        antigravity_running: running,
        message: if !enabled {
            "底栏状态条已关闭".to_string()
        } else if !running {
            "等待 Antigravity 启动".to_string()
        } else {
            message
        },
    }
}

pub fn request_dispose() {
    DISPOSE_REQUESTED.store(true, Ordering::SeqCst);
    wake_capsule_now();
}

fn shutdown_done_gate() -> &'static (Mutex<bool>, Condvar) {
    SHUTDOWN_DONE_GATE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn mark_capsule_shutdown_done() {
    let (lock, cvar) = shutdown_done_gate();
    if let Ok(mut done) = lock.lock() {
        *done = true;
        cvar.notify_all();
    }
}

/// 通知后台 CDP 服务退出，并直接绕过主循环阻塞即时并发清理全部已连接页面（胶囊 DOM、升级项屏蔽、fetch 钩子与 CDP 绑定）
pub fn shutdown_capsule_sync() {
    if SHUTDOWN_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return;
    }
    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
    DISPOSE_REQUESTED.store(true, Ordering::SeqCst);
    UPDATE_READY.store(false, Ordering::SeqCst);
    persist_daemon_runtime_snapshot(false, false, true);
    wake_capsule_now();

    if !STARTED.load(Ordering::SeqCst) {
        return;
    }

    // 1. 立即取出全部活跃 PageWorkerHandle 直接并发发送无条件卸载命令（不受主循环正在进行的 RPC/sleep 阻塞）
    let mut live_workers: Vec<PageWorkerHandle> = LIVE_PAGE_WORKERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map(|mut map| map.drain().map(|(_, w)| w).collect())
        .unwrap_or_default();
    if live_workers.is_empty() {
        if let Some(w) = ACTIVE_WORKER_REF
            .get_or_init(|| Mutex::new(None))
            .lock()
            .ok()
            .and_then(|mut g| g.take())
        {
            live_workers.push(w);
        }
    } else {
        clear_active_worker_ref();
    }

    if !live_workers.is_empty() && tokio::runtime::Handle::try_current().is_err() {
        crate::service::runtime().block_on(async move {
            let futs = live_workers.iter().map(full_cleanup_page_worker);
            let _ = tokio::time::timeout(
                Duration::from_millis(1200),
                futures_util::future::join_all(futs),
            )
            .await;
        });
        mark_capsule_shutdown_done();
        return;
    }

    let (lock, cvar) = shutdown_done_gate();
    if let Ok(done) = lock.lock() {
        if !*done {
            let _ = cvar.wait_timeout_while(done, Duration::from_millis(1200), |d| !*d);
        }
    }
}

pub fn set_native_login_capture_active(active: bool) {
    NATIVE_LOGIN_CAPTURE_ACTIVE.store(active, Ordering::SeqCst);
    wake_capsule_now();
}

pub fn is_official_update_ready() -> bool {
    UPDATE_READY.load(Ordering::SeqCst)
}

pub fn get_verified_ls_email_public() -> Option<String> {
    get_verified_ls_email()
}

pub fn reset_auto_rotate_circuit_breaker() {
    if let Ok(mut st) = AUTO_ROTATE_STATE
        .get_or_init(|| Mutex::new(AutoRotateState::default()))
        .lock()
    {
        st.consecutive_failures = 0;
        st.tripped = false;
        st.last_no_candidate_key = None;
    }
}

fn clear_active_worker_ref() {
    if let Ok(mut guard) = ACTIVE_WORKER_REF
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = None;
    }
}

pub fn invalidate_ls_quota_cache() {
    if let Ok(mut guard) = LAST_VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
    if let Ok(mut guard) = LS_QUOTA_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
    if let Ok(mut guard) = PASSIVE_LS_QUOTA_PUSH.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
    wake_capsule_now();
}

fn get_verified_ls_email() -> Option<String> {
    LAST_VERIFIED_LS_EMAIL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
}

fn set_verified_ls_email(email: &str) {
    if let Ok(mut guard) = LAST_VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(email.trim().to_string());
    }
}

fn build_bundle() -> (String, String) {
    let owner = owner_ts();
    let mut hasher = Sha256::new();
    hasher.update(DECK_JS_TEMPLATE.as_bytes());
    let hash = format!("{:x}", hasher.finalize())[..16].to_string();
    let code = DECK_JS_TEMPLATE
        .replace("__AGYKIT_OWNER__", &owner.to_string())
        .replace("__AGYKIT_HASH__", &format!("\"{}\"", hash));
    (code, hash)
}

// ======================= Protobuf 轻量解析 =======================

enum PbVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn read_varint(buf: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut val: u64 = 0;
    let mut shift: u32 = 0;
    while i < buf.len() {
        let b = buf[i];
        i += 1;
        if shift < 64 {
            val |= ((b & 0x7f) as u64) << shift;
        }
        if (b & 0x80) == 0 {
            return Some((val, i));
        }
        shift += 7;
        if shift > 70 {
            return None;
        }
    }
    None
}

fn parse_pb_map(buf: &[u8]) -> HashMap<u32, Vec<PbVal<'_>>> {
    let mut fields: HashMap<u32, Vec<PbVal<'_>>> = HashMap::new();
    let mut i = 0usize;
    while i < buf.len() {
        let Some((tag, next_i)) = read_varint(buf, i) else {
            break;
        };
        i = next_i;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        if fn_num == 0 {
            break;
        }
        match wt {
            0 => {
                let Some((val, n_i)) = read_varint(buf, i) else {
                    break;
                };
                i = n_i;
                fields.entry(fn_num).or_default().push(PbVal::Varint(val));
            }
            2 => {
                let Some((len, n_i)) = read_varint(buf, i) else {
                    break;
                };
                i = n_i;
                let len = len as usize;
                if i.saturating_add(len) > buf.len() {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbVal::Bytes(&buf[i..i + len]));
                i += len;
            }
            5 => {
                if i + 4 > buf.len() {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbVal::Bytes(&buf[i..i + 4]));
                i += 4;
            }
            1 => {
                if i + 8 > buf.len() {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbVal::Bytes(&buf[i..i + 8]));
                i += 8;
            }
            _ => break,
        }
    }
    fields
}

fn pb_first_varint(map: &HashMap<u32, Vec<PbVal<'_>>>, key: u32) -> Option<u64> {
    map.get(&key)?.iter().find_map(|v| match v {
        PbVal::Varint(n) => Some(*n),
        _ => None,
    })
}

fn pb_first_bytes<'a>(map: &'a HashMap<u32, Vec<PbVal<'a>>>, key: u32) -> Option<&'a [u8]> {
    map.get(&key)?.iter().find_map(|v| match v {
        PbVal::Bytes(b) => Some(*b),
        _ => None,
    })
}

fn parse_timestamp_sec(buf: &[u8]) -> f64 {
    let m = parse_pb_map(buf);
    let sec = pb_first_varint(&m, 1).unwrap_or(0) as f64;
    let ns = pb_first_varint(&m, 2).unwrap_or(0) as f64;
    if sec > 0.0 {
        sec + ns / 1e9
    } else {
        0.0
    }
}

fn parse_duration_sec(buf: &[u8]) -> Option<f64> {
    let m = parse_pb_map(buf);
    if !m.contains_key(&1) && !m.contains_key(&2) {
        return None;
    }
    let sec = pb_first_varint(&m, 1).unwrap_or(0) as f64;
    let ns = pb_first_varint(&m, 2).unwrap_or(0) as f64;
    Some(sec + ns / 1e9)
}

// ======================= SQLite 会话库只读直读 =======================

struct ParsedGenRow {
    context_tokens: u64,
    max_context_tokens: u64,
    checkpoint_step_idx: u64,
    gen_tokens: u64,
    ttft_sec: Option<f64>,
    stream_sec: Option<f64>,
}

fn parse_gen_row(data: &[u8]) -> Option<ParsedGenRow> {
    let top = parse_pb_map(data);
    let m1_bytes = pb_first_bytes(&top, 1)?;
    let m1 = parse_pb_map(m1_bytes);

    let usage = pb_first_bytes(&m1, 4)
        .map(parse_pb_map)
        .unwrap_or_default();
    let uncached_in = pb_first_varint(&usage, 2).unwrap_or(0);
    let cached_in = pb_first_varint(&usage, 5).unwrap_or(0);
    let total_gen = pb_first_varint(&usage, 3).unwrap_or(0);
    let think_tokens = pb_first_varint(&usage, 9).unwrap_or(0);
    let out_tokens = pb_first_varint(&usage, 10).unwrap_or(0);
    let gen_tokens = if think_tokens + out_tokens > 0 {
        think_tokens + out_tokens
    } else {
        total_gen
    };

    let mut max_context_tokens = 0u64;
    let mut checkpoint_step_idx = 0u64;
    if let Some(m9_b) = pb_first_bytes(&m1, 9) {
        let m9 = parse_pb_map(m9_b);
        checkpoint_step_idx = pb_first_varint(&m9, 1).unwrap_or(0);
        if let Some(m10_b) = pb_first_bytes(&m9, 10) {
            let m10 = parse_pb_map(m10_b);
            max_context_tokens = pb_first_varint(&m10, 4).unwrap_or(0);
        }
    }

    let ttft_sec = pb_first_bytes(&m1, 11).and_then(parse_duration_sec);
    let stream_sec = pb_first_bytes(&m1, 12).and_then(parse_duration_sec);

    Some(ParsedGenRow {
        context_tokens: uncached_in.saturating_add(cached_in),
        max_context_tokens,
        checkpoint_step_idx,
        gen_tokens,
        ttft_sec,
        stream_sec,
    })
}

fn parse_step15_speed_sample(meta_bytes: &[u8]) -> Option<SpeedSample> {
    let sm = parse_pb_map(meta_bytes);
    let t1_sec = pb_first_bytes(&sm, 1).map(parse_timestamp_sec).unwrap_or(0.0);
    let t7_sec = pb_first_bytes(&sm, 7).map(parse_timestamp_sec).unwrap_or(0.0);
    if t1_sec <= 0.0 || t7_sec <= t1_sec {
        return None;
    }
    let dt = t7_sec - t1_sec;
    if dt < 0.05 {
        return None;
    }
    let usage_b = pb_first_bytes(&sm, 9)?;
    let u = parse_pb_map(usage_b);
    let th = pb_first_varint(&u, 9).unwrap_or(0);
    let ou = pb_first_varint(&u, 10).unwrap_or(0);
    let gen = if th + ou > 0 {
        th + ou
    } else {
        pb_first_varint(&u, 3).unwrap_or(0)
    };
    (gen > 0).then_some((t7_sec, gen, dt))
}

fn aggregate_gen_rows_snapshot(
    gen_rows: &[ParsedGenRow],
    compact_count: u32,
) -> ConversationSnapshot {
    let mut snap = ConversationSnapshot {
        compact_count,
        ..ConversationSnapshot::default()
    };
    let mut prev_cp = 0u64;
    let mut prev_ctx = 0u64;
    let mut compacted_saved = 0u64;

    for row in gen_rows {
        if row.max_context_tokens > 0 {
            snap.max_context_tokens = row.max_context_tokens;
        }
        if let (Some(ttft), Some(stream)) = (row.ttft_sec, row.stream_sec) {
            let total_dt = ttft + stream;
            if row.gen_tokens > 0 && total_dt >= 0.05 {
                snap.last_tps = ((row.gen_tokens as f64 / total_dt) * 10.0).round() / 10.0;
            }
        }
        if row.context_tokens > 0 {
            if row.checkpoint_step_idx > 0 && row.checkpoint_step_idx != prev_cp {
                compacted_saved =
                    compacted_saved.saturating_add(prev_ctx.saturating_sub(row.context_tokens));
                prev_cp = row.checkpoint_step_idx;
            }
            prev_ctx = row.context_tokens;
            snap.context_tokens = row.context_tokens;
        }
    }
    snap.total_context_tokens = snap.context_tokens.saturating_add(compacted_saved);
    snap
}

fn compute_weighted_tps(samples: &[SpeedSample], cutoff_sec: f64) -> f64 {
    let mut total_gen = 0u64;
    let mut total_dt = 0.0f64;
    for &(end_ts, gen_tokens, dt_sec) in samples {
        if end_ts >= cutoff_sec && gen_tokens > 0 && dt_sec >= 0.05 {
            total_gen = total_gen.saturating_add(gen_tokens);
            total_dt += dt_sec;
        }
    }
    if total_gen > 0 && total_dt >= 0.05 {
        ((total_gen as f64 / total_dt) * 10.0).round() / 10.0
    } else {
        0.0
    }
}

fn db_fingerprint(db_path: &Path) -> Option<String> {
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

fn resolve_conversation_db(conv_id: &str) -> Option<PathBuf> {
    if conv_id.is_empty()
        || !conv_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let home = dirs::home_dir()?;
    let candidate = home
        .join(".gemini")
        .join("antigravity")
        .join("conversations")
        .join(format!("{}.db", conv_id));
    candidate.is_file().then_some(candidate)
}

fn read_conversation_snapshot_sync(conv_id: &str) -> Option<(String, ConversationSnapshot)> {
    let db_path = resolve_conversation_db(conv_id)?;
    let fp = db_fingerprint(&db_path)?;

    let cache = CONV_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_fp, snap)) = guard.get(conv_id) {
            if cached_fp == &fp {
                return Some((fp, snap.clone()));
            }
        }
    }

    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));

    let mut gen_rows: Vec<ParsedGenRow> = Vec::new();
    let mut stmt = conn
        .prepare("SELECT data FROM gen_metadata ORDER BY idx ASC")
        .ok()?;
    let rows = stmt
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .ok()?;
    for row_res in rows {
        let bytes = row_res.ok()?;
        if let Some(parsed) = parse_gen_row(&bytes) {
            gen_rows.push(parsed);
        }
    }

    let compact_count = conn
        .query_row(
            "SELECT COUNT(*) FROM steps WHERE step_type = 23",
            [],
            |row| row.get::<_, u32>(0),
        )
        .ok()?;

    let mut snap = aggregate_gen_rows_snapshot(&gen_rows, compact_count);

    // 若 gen_metadata 未记录耗时，回退读取最后一条模型生成步骤 (step_type = 15) 计算实时速率
    if snap.last_tps <= 0.0 {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT metadata FROM steps WHERE step_type = 15 AND metadata IS NOT NULL ORDER BY idx DESC LIMIT 1",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                if let Ok(Some(row)) = rows.next() {
                    if let Ok(meta_bytes) = row.get::<_, Vec<u8>>(0) {
                        if let Some((_, gen, dt)) = parse_step15_speed_sample(&meta_bytes) {
                            snap.last_tps = ((gen as f64 / dt) * 10.0).round() / 10.0;
                        }
                    }
                }
            }
        }
    }

    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 24 {
            guard.clear();
        }
        guard.insert(conv_id.to_string(), (fp.clone(), snap.clone()));
    }
    Some((fp, snap))
}

async fn read_conversation_snapshot_async(conv_id: &str) -> (String, ConversationSnapshot) {
    if conv_id.is_empty() {
        return (String::new(), ConversationSnapshot::default());
    }
    let cid = conv_id.to_string();
    tokio::task::spawn_blocking(move || read_conversation_snapshot_sync(&cid))
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| (String::new(), ConversationSnapshot::default()))
}

fn db_latest_mtime_sec(db_path: &Path) -> f64 {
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

fn read_db_speed_samples(db_path: &Path) -> Option<Vec<SpeedSample>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let mut out = Vec::new();
    let mut stmt = conn
        .prepare("SELECT metadata FROM steps WHERE step_type = 15 AND metadata IS NOT NULL")
        .ok()?;
    let rows = stmt
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .ok()?;
    for row_res in rows {
        let meta_bytes = row_res.ok()?;
        if let Some(sample) = parse_step15_speed_sample(&meta_bytes) {
            out.push(sample);
        }
    }
    Some(out)
}

/// 扫描最近 1 小时活跃的全部对话库，计算全局加权平均生成速率 (tok/s)
fn compute_global_avg_tps_1h() -> f64 {
    let Some(home) = dirs::home_dir() else {
        return 0.0;
    };
    let conv_dir = home.join(".gemini").join("antigravity").join("conversations");
    let Ok(entries) = fs::read_dir(&conv_dir) else {
        return 0.0;
    };
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let cutoff_sec = now_sec - 3600.0;

    let mut recent_paths = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("db") || !path.is_file() {
            continue;
        }
        if db_latest_mtime_sec(&path) >= cutoff_sec {
            recent_paths.push(path);
        }
    }

    let recent_set: HashSet<PathBuf> = recent_paths.iter().cloned().collect();
    let cache = GLOBAL_TPS_DB_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut all_samples: Vec<SpeedSample> = Vec::new();

    for path in recent_paths {
        let Some(fp) = db_fingerprint(&path) else {
            continue;
        };
        let cached = cache
            .lock()
            .ok()
            .and_then(|g| g.get(&path).filter(|(f, _)| f == &fp).map(|(_, s)| s.clone()));
        let samples = match cached {
            Some(s) => s,
            None => match read_db_speed_samples(&path) {
                Some(fresh) => {
                    if let Ok(mut g) = cache.lock() {
                        g.insert(path.clone(), (fp, fresh.clone()));
                    }
                    fresh
                }
                None => continue,
            },
        };
        all_samples.extend(samples);
    }

    if let Ok(mut g) = cache.lock() {
        g.retain(|k, _| recent_set.contains(k));
    }

    compute_weighted_tps(&all_samples, cutoff_sec)
}

async fn read_global_avg_tps_1h_cached() -> f64 {
    let cache = GLOBAL_TPS_1H_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((ts, val)) = guard.as_ref() {
            if ts.elapsed() < Duration::from_secs(10) {
                return *val;
            }
        }
    }
    let val = tokio::task::spawn_blocking(compute_global_avg_tps_1h)
        .await
        .unwrap_or(0.0);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), val));
    }
    val
}

// ======================= 双源模型配额同步 =======================

fn collect_emails_recursive(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase().replace('_', "");
                if matches!(
                    kl.as_str(),
                    "email" | "useremail" | "accountemail" | "primaryemail" | "emailaddress"
                ) {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| s.contains('@')) {
                        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(s)) {
                            out.push(s.to_string());
                        }
                    }
                }
                collect_emails_recursive(v, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_emails_recursive(item, out);
            }
        }
        _ => {}
    }
}

fn has_explicit_unauth_flag(val: &serde_json::Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    for (k, v) in obj {
        let kl = k.to_ascii_lowercase().replace('_', "");
        if matches!(kl.as_str(), "hastoken" | "authenticated" | "isauthenticated" | "valid")
            && v.as_bool() == Some(false)
        {
            return true;
        }
        if matches!(kl.as_str(), "signedout" | "loggedout") && v.as_bool() == Some(true) {
            return true;
        }
        if v.is_object() && has_explicit_unauth_flag(v) {
            return true;
        }
    }
    false
}

fn extract_quota_groups_array(val: Option<&serde_json::Value>) -> Option<&Vec<serde_json::Value>> {
    let v = val?;
    v.pointer("/response/groups")
        .or_else(|| v.get("groups"))
        .and_then(|g| g.as_array())
}

/// 从同源 RPC 聚合包中提取客户端唯一一致的已登录邮箱（若发现多邮箱冲突或显式未认证则返回 None）
fn extract_single_aligned_ls_email(bundle: &serde_json::Value) -> Option<String> {
    if bundle.get("authStatus").is_some_and(has_explicit_unauth_flag) {
        return None;
    }
    let mut seen_emails = Vec::new();
    for key in ["authStatus", "userStatus", "localUserInfo", "fetchedUserInfo"] {
        if let Some(sub) = bundle.get(key) {
            collect_emails_recursive(sub, &mut seen_emails);
        }
    }
    let first = seen_emails.first()?.clone();
    if seen_emails
        .iter()
        .all(|e| e.eq_ignore_ascii_case(&first))
    {
        Some(first)
    } else {
        None
    }
}

/// 校验客户端同源内存身份是否与预期账号一致（不再被过时的 FetchUserInfo==200 硬门禁卡死）
fn is_ls_quota_identity_aligned(bundle: &serde_json::Value, expected_email: &str) -> bool {
    let expected = expected_email.trim();
    if expected.is_empty() {
        return false;
    }
    if bundle.get("authStatus").is_some_and(has_explicit_unauth_flag) {
        return false;
    }
    let mut seen_emails = Vec::new();
    for key in ["authStatus", "userStatus", "localUserInfo", "fetchedUserInfo"] {
        if let Some(sub) = bundle.get(key) {
            collect_emails_recursive(sub, &mut seen_emails);
        }
    }
    !seen_emails.is_empty()
        && seen_emails
            .iter()
            .all(|e| e.eq_ignore_ascii_case(expected))
}

fn is_local_state_db_email_aligned(expected_email: &str) -> bool {
    let expected = expected_email.trim();
    if expected.is_empty() {
        return false;
    }
    crate::modules::antigravity_paths::legacy_state_db_path()
        .ok()
        .and_then(|p| crate::modules::db::read_state_db_user_email(&p))
        .is_some_and(|e| e.eq_ignore_ascii_case(expected))
}

async fn sync_captured_headers_to_page(worker: &PageWorkerHandle) {
    let headers_opt = worker.state_rx.lock().ok().and_then(|mut st| {
        if st.headers_dirty && !st.captured_headers.is_empty() {
            st.headers_dirty = false;
            Some(st.captured_headers.clone())
        } else {
            None
        }
    });
    let Some(hdrs) = headers_opt else {
        return;
    };
    if let Ok(hdr_json) = serde_json::to_string(&hdrs) {
        let _ = cdp_eval(worker, SAME_ORIGIN_RPC_JS).await;
        let expr = format!("globalThis.__agyKitRpc?.injectHeaders({})??false", hdr_json);
        let _ = cdp_eval(worker, &expr).await;
    }
}

async fn fetch_quota_summary_bundle_via_worker(
    worker: &PageWorkerHandle,
) -> Option<serde_json::Value> {
    let _ = cdp_eval(worker, SAME_ORIGIN_RPC_JS).await;
    sync_captured_headers_to_page(worker).await;
    cdp_eval_async_with_timeout(
        worker,
        "globalThis.__agyKitRpc.fetchQuotaSummary()",
        Duration::from_secs(4),
    )
    .await
}

fn extract_display_name_recursive(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase().replace('_', "");
                if matches!(kl.as_str(), "name" | "displayname" | "fullname") {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty() && !s.contains('@')) {
                        return Some(s.to_string());
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = extract_display_name_recursive(v) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => arr.iter().find_map(extract_display_name_recursive),
        _ => None,
    }
}

fn build_quota_data_from_ls_summary_items(items: &[serde_json::Value]) -> Option<crate::models::QuotaData> {
    let mut quota = crate::models::QuotaData::new();
    let mut added = 0usize;
    for g in items {
        let Some(bs) = g.get("buckets").and_then(|v| v.as_array()) else {
            continue;
        };
        for b in bs {
            let Some(bucket_id) = b
                .get("bucketId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(frac) = b.get("remainingFraction").and_then(|v| v.as_f64()) else {
                continue;
            };
            let display_name = b
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let reset_time = b
                .get("resetTime")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pct = crate::modules::quota::fraction_to_percentage(frac);
            quota.add_model(bucket_id.to_string(), display_name, pct, reset_time);
            added += 1;
        }
    }
    if added == 0 {
        return None;
    }
    let now_ts = chrono::Utc::now().timestamp();
    quota.last_updated = now_ts;
    quota.quota_summary_stale = false;
    quota.quota_summary_updated_at = Some(now_ts);
    Some(quota)
}

/// 通过已连接的本地只读 CDP 通道（或临时发现页面）抓取当前官方客户端登录身份与初始额度快照
pub async fn probe_local_live_account_snapshot() -> Option<LocalLiveAccountSnapshot> {
    let existing = ACTIVE_WORKER_REF
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|w| !w.closed.load(Ordering::SeqCst));

    let temp_worker = if existing.is_none() {
        let pages = discover_cdp_pages().await.ok()?;
        let ws_url = pages.into_iter().find_map(|p| p.ws_url)?;
        spawn_page_worker(ws_url).await.ok()
    } else {
        None
    };

    let worker = existing.as_ref().or(temp_worker.as_ref())?;
    let bundle = fetch_quota_summary_bundle_via_worker(worker).await?;
    if bundle.get("authStatus").is_some_and(has_explicit_unauth_flag) {
        return None;
    }

    let mut emails = Vec::new();
    for key in ["authStatus", "userStatus", "localUserInfo"] {
        if let Some(sub) = bundle.get(key) {
            collect_emails_recursive(sub, &mut emails);
        }
    }
    let email = emails.into_iter().next();
    let display_name = ["userStatus", "localUserInfo", "authStatus"]
        .iter()
        .find_map(|k| bundle.get(*k).and_then(extract_display_name_recursive));
    let quota = extract_quota_groups_array(bundle.get("quotaSummary"))
        .and_then(|items| build_quota_data_from_ls_summary_items(items));

    if email.is_none() && quota.is_none() {
        return None;
    }
    Some(LocalLiveAccountSnapshot {
        email,
        display_name,
        quota,
    })
}

/// 切出热账号关闭官方客户端前，主动拉取最后一次本地面板额度快照落盘（含剩余额度与预计重置时间）
pub async fn flush_current_hot_account_quota_before_switch() {
    let Some(worker) = ACTIVE_WORKER_REF
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|w| !w.closed.load(Ordering::SeqCst))
    else {
        return;
    };
    let Ok(Some(acc)) = crate::modules::get_current_account() else {
        return;
    };
    let cur_email = acc.email.trim().to_string();
    if cur_email.is_empty() {
        return;
    }
    if let Some(bundle) = fetch_quota_summary_bundle_via_worker(&worker).await {
        if is_ls_quota_identity_aligned(&bundle, &cur_email) {
            if let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned() {
                let acc_id = acc.id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = apply_ls_summary_items_to_account(&acc_id, &items);
                })
                .await;
            }
        }
    }
}

/// 点击官方 Antigravity 右上角 `Restart to Update →` 按钮触发更新，并异步监控更新后快捷方式与 CDP 参数自愈
pub async fn trigger_official_update_restart() -> Result<String, String> {
    let worker = ACTIVE_WORKER_REF
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|w| !w.closed.load(Ordering::SeqCst))
        .ok_or_else(|| "当前未连接到 Antigravity 客户端页面，无法触发更新".to_string())?;

    let clicked = cdp_eval(&worker, CLICK_OFFICIAL_UPDATE_JS)
        .await
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !clicked {
        UPDATE_READY.store(false, Ordering::SeqCst);
        persist_daemon_runtime_snapshot(get_runtime_status().cdp_connected, false, false);
        return Err("未检测到可点击的 Restart to Update 按钮，当前可能已是最新版本".to_string());
    }

    UPDATE_READY.store(false, Ordering::SeqCst);
    persist_daemon_runtime_snapshot(get_runtime_status().cdp_connected, false, false);
    crate::modules::logger::log_info("[Update] 已点击官方 Restart to Update 按钮，等待客户端更新重启并自愈 CDP 参数...");

    // 后台异步执行更新后快捷方式与 CDP 自愈（官方更新器拉起的新进程通常不带 --remote-debugging-port=0）
    crate::service::spawn(async {
        tokio::time::sleep(Duration::from_secs(18)).await;
        let cfg = crate::modules::config::get_user_config();
        let follow = cfg.launch_with_antigravity;
        let _ = tokio::task::spawn_blocking(move || {
            crate::modules::process::sync_startup_shortcuts(follow, true);
        })
        .await;

        // 轮询 12 秒看新进程是否已自动开启 CDP
        let mut cdp_ok = false;
        for _ in 0..6 {
            if discover_cdp_pages().await.is_ok_and(|p| !p.is_empty()) {
                cdp_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if !cdp_ok
            && !NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst)
            && crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() > 0
        {
            let running = tokio::task::spawn_blocking(crate::modules::process::is_antigravity_running)
                .await
                .unwrap_or(false);
            if running {
                crate::modules::logger::log_info(
                    "[Update] 更新后新 Antigravity 进程未携带本地回环 CDP 参数，执行一次空闲优雅重拉起自愈...",
                );
                let _ = crate::service::relaunch_antigravity_with_capsule().await;
            }
        }
    });

    Ok("已触发 Antigravity 官方更新重启（约 20 秒后自动恢复本地连接）".to_string())
}

fn is_all_5h_full(groups: &[QuotaGroupView]) -> bool {
    let mut found_5h = false;
    for g in groups {
        for b in &g.buckets {
            if b.window == "5h" {
                found_5h = true;
                if crate::modules::quota::fraction_to_percentage(b.remaining_fraction) < 100 {
                    return false;
                }
            }
        }
    }
    found_5h
}

async fn fetch_quota_groups_dual_source(
    any_worker: Option<&PageWorkerHandle>,
    active_conv_fp: &str,
) -> Vec<QuotaGroupView> {
    // 正在执行账号切换或原生登录捕获时，严禁将过渡期面板写回本地热账号
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
        || NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst)
    {
        return build_quota_groups_from_local_account();
    }

    let cur_acc = crate::modules::get_current_account().ok().flatten();
    let cur_email = cur_acc
        .as_ref()
        .map(|a| a.email.trim().to_string())
        .unwrap_or_default();

    // 5h=100% 且活跃对话指纹未变时，将本地同源 RPC 同步间隔自动从 3s 退避至 30s
    let effective_interval = {
        let state = LS_QUOTA_BACKOFF_STATE.get_or_init(|| Mutex::new((String::new(), false)));
        match state.lock() {
            Ok(guard) if guard.1 && guard.0 == active_conv_fp => LS_QUOTA_IDLE_BACKOFF_INTERVAL,
            _ => LS_QUOTA_SYNC_INTERVAL,
        }
    };

    let cache = LS_QUOTA_CACHE.get_or_init(|| Mutex::new(None));

    // 源 0（零额外请求毫秒级同步）：消费刚刚通过 CDP Network 被动截获的官方 RetrieveUserQuotaSummary 最新响应
    let passive_items = PASSIVE_LS_QUOTA_PUSH
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|mut guard| {
            let fresh = guard
                .as_ref()
                .is_some_and(|(ts, items)| ts.elapsed() < Duration::from_secs(10) && !items.is_empty());
            if fresh {
                guard.take().map(|(_, items)| items)
            } else {
                None
            }
        });
    if let (Some(items), Some(acc)) = (passive_items, cur_acc.as_ref()) {
        let identity_ok = get_verified_ls_email()
            .is_some_and(|e| e.eq_ignore_ascii_case(&cur_email))
            || is_local_state_db_email_aligned(&cur_email);
        if identity_ok {
            let acc_id = acc.id.clone();
            let items_owned = items.clone();
            let synced = tokio::task::spawn_blocking(move || {
                sync_ls_summary_to_verified_account(&acc_id, &items_owned)
            })
            .await
            .ok()
            .flatten();
            let (parsed, updated_quota_opt) = match synced {
                Some((groups, q)) => (groups, Some(q)),
                None => (parse_ls_quota_groups(&items), None),
            };
            if !parsed.is_empty() {
                let all_5h_full = is_all_5h_full(&parsed);
                if let Ok(mut b) = LS_QUOTA_BACKOFF_STATE
                    .get_or_init(|| Mutex::new((String::new(), false)))
                    .lock()
                {
                    *b = (active_conv_fp.to_string(), all_5h_full);
                }
                if let Ok(mut guard) = cache.lock() {
                    *guard = Some((Instant::now(), cur_email.clone(), parsed.clone()));
                }
                if let Some(ref latest_q) = updated_quota_opt {
                    maybe_trigger_auto_rotate_if_exhausted(&acc.id, &cur_email, latest_q);
                }
                return parsed;
            }
        }
    }

    if !cur_email.is_empty() {
        if let Ok(guard) = cache.lock() {
            if let Some((ts, cached_email, groups)) = guard.as_ref() {
                if ts.elapsed() < effective_interval
                    && cached_email.eq_ignore_ascii_case(&cur_email)
                    && !groups.is_empty()
                {
                    return groups.clone();
                }
            }
        }
    }

    // 源 1：通过已连接的同源页面实时调用 RetrieveUserQuotaSummary，并执行邮箱身份对齐校验
    if let (Some(worker), Some(acc)) = (any_worker, cur_acc.as_ref()) {
        if let Some(bundle) = fetch_quota_summary_bundle_via_worker(worker).await {
            let direct_aligned = is_ls_quota_identity_aligned(&bundle, &cur_email);
            let single_ls_email = extract_single_aligned_ls_email(&bundle);
            // 若官方 RPC 未带出邮箱但无 unauth 标记，且 state.vscdb 记录的登录邮箱与当前号一致，同样放行
            let db_fallback_aligned = !direct_aligned
                && single_ls_email.is_none()
                && !bundle.get("authStatus").is_some_and(has_explicit_unauth_flag)
                && is_local_state_db_email_aligned(&cur_email);

            // 若客户端实际登录的是本地账号库里的另一账号（用户直接在官方端登录切换），自动对齐同步
            let (target_acc_id, target_email, aligned) = if direct_aligned || db_fallback_aligned {
                (acc.id.clone(), cur_email.clone(), true)
            } else if let Some(ref ls_email) = single_ls_email {
                let ls_email_owned = ls_email.clone();
                let matched_local = tokio::task::spawn_blocking(move || {
                    let list = crate::modules::list_accounts().ok()?;
                    let found = list
                        .into_iter()
                        .find(|a| a.email.eq_ignore_ascii_case(&ls_email_owned))?;
                    let _ = crate::modules::account::restore_current_account_id(Some(found.id.clone()));
                    Some((found.id, found.email))
                })
                .await
                .ok()
                .flatten();
                if let Some((id, em)) = matched_local {
                    crate::modules::logger::log_info(&format!(
                        "[Capsule] 检测到官方客户端当前登录账号为 {}，已自动对齐本地活跃账号",
                        em
                    ));
                    events::emit(AppEvent::AccountsChanged);
                    (id, em, true)
                } else {
                    (acc.id.clone(), cur_email.clone(), false)
                }
            } else {
                (acc.id.clone(), cur_email.clone(), false)
            };

            if aligned {
                set_verified_ls_email(&target_email);
                if let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned()
                {
                    let acc_id = target_acc_id.clone();
                    let items_owned = items.clone();
                    let synced = tokio::task::spawn_blocking(move || {
                        sync_ls_summary_to_verified_account(&acc_id, &items_owned)
                    })
                    .await
                    .ok()
                    .flatten();
                    let (parsed, updated_quota_opt) = match synced {
                        Some((groups, q)) => (groups, Some(q)),
                        None => (parse_ls_quota_groups(&items), None),
                    };
                    if !parsed.is_empty() {
                        let all_5h_full = is_all_5h_full(&parsed);
                        if let Ok(mut b) = LS_QUOTA_BACKOFF_STATE
                            .get_or_init(|| Mutex::new((String::new(), false)))
                            .lock()
                        {
                            *b = (active_conv_fp.to_string(), all_5h_full);
                        }
                        if let Ok(mut guard) = cache.lock() {
                            *guard = Some((Instant::now(), target_email.clone(), parsed.clone()));
                        }
                        if let Some(ref latest_q) = updated_quota_opt {
                            maybe_trigger_auto_rotate_if_exhausted(&target_acc_id, &target_email, latest_q);
                        }
                        return parsed;
                    }
                }
            } else if bundle.get("quotaHttpStatus").and_then(|v| v.as_u64()) == Some(200) {
                crate::modules::logger::log_warn(&format!(
                    "[Capsule] 拦截到客户端内存身份与当前激活账号 ({}) 未对齐，跳过旧号配额同步并回退本地配额",
                    cur_email
                ));
            }
        }
    }

    // 源 2：无感回退至 AgyKit 本地当前激活账号配额缓存
    build_quota_groups_from_local_account()
}

/// 实时检测热账号余额归零 → 自动选号切换并续跑暂停任务（带 60s 冷却 + 连续 2 次失败熔断保护）
fn maybe_trigger_auto_rotate_if_exhausted(
    current_id: &str,
    current_email: &str,
    quota: &crate::models::QuotaData,
) {
    if NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst)
        || crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
    {
        return;
    }
    let cfg = crate::modules::config::get_user_config();
    let mode = cfg.auto_switch_mode.trim().to_ascii_lowercase();
    if mode == "off" || mode.is_empty() {
        return;
    }
    let now_ts = chrono::Utc::now().timestamp();
    let Some(exhausted_target) =
        crate::modules::quota::detect_exhausted_target_for_mode(quota, &mode, now_ts)
    else {
        return;
    };

    let state_lock = AUTO_ROTATE_STATE.get_or_init(|| Mutex::new(AutoRotateState::default()));
    {
        let Ok(st) = state_lock.lock() else {
            return;
        };
        if st.tripped {
            return;
        }
        if st.last_attempt.is_some_and(|t| t.elapsed() < AUTO_ROTATE_COOLDOWN) {
            return;
        }
    }

    let Ok(accounts) = crate::modules::list_accounts() else {
        return;
    };
    let candidate = crate::modules::quota::select_best_auto_rotate_candidate(
        &accounts,
        current_id,
        exhausted_target,
        now_ts,
    );

    let Some(selection) = candidate else {
        let key = (
            current_email.to_string(),
            format!("{}:{}", mode, exhausted_target.label()),
        );
        let should_notify = state_lock
            .lock()
            .map(|mut st| {
                if st.last_no_candidate_key.as_ref() == Some(&key) {
                    false
                } else {
                    st.last_no_candidate_key = Some(key);
                    true
                }
            })
            .unwrap_or(false);
        if should_notify {
            crate::modules::logger::log_warn(&format!(
                "[AutoRotate] 当前账号 {} {} 组已归零 (mode={})，但满血账号池（Ultra/Pro/Pixel）暂无该组可用候选",
                current_email,
                exhausted_target.label(),
                mode
            ));
            crate::modules::telegram::notify_if_enabled(format!(
                "⚠️ 自动切号提醒：当前账号 {} {} 额度已归零（策略: {}），但满血池（Ultra/Pro/Pixel）中暂无对应组可用候选账号（已自动跳过 Edu/Free）。",
                current_email,
                exhausted_target.label(),
                mode
            ));
        }
        return;
    };

    if let Ok(mut st) = state_lock.lock() {
        st.last_attempt = Some(Instant::now());
        st.last_no_candidate_key = None;
    }

    let next_acc = selection.account;
    let target_id = next_acc.id.clone();
    let target_email = next_acc.email.clone();
    let from_email = current_email.to_string();
    crate::modules::logger::log_info(&format!(
        "[AutoRotate] 检测到 {} {} 组余额归零 (mode={})，优选满血账号 {}（{}）",
        from_email,
        selection.target.label(),
        mode,
        target_email,
        selection.reason
    ));

    crate::service::spawn(async move {
        match crate::service::perform_switch_account_internal(
            target_id,
            None,
            crate::service::SwitchTriggerSource::AutoRotate,
        )
        .await
        {
            Ok(_) => {
                reset_auto_rotate_circuit_breaker();
                events::emit(AppEvent::AccountsChanged);
            }
            Err(err) => {
                crate::modules::logger::log_warn(&format!(
                    "[AutoRotate] 自动切号失败 ({} -> {}): {}",
                    from_email, target_email, err
                ));
                let tripped_now = AUTO_ROTATE_STATE
                    .get_or_init(|| Mutex::new(AutoRotateState::default()))
                    .lock()
                    .map(|mut st| {
                        st.consecutive_failures += 1;
                        if st.consecutive_failures >= 2 {
                            st.tripped = true;
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if tripped_now {
                    crate::modules::telegram::notify_if_enabled(format!(
                        "🛑 自动切号已熔断：连续 2 次自动切号失败（最近错误：{}），已暂停自动切号防死循环，请人工处理或手动切号恢复。",
                        err
                    ));
                }
            }
        }
    });
}

fn summary_buckets_snapshot(quota: &crate::models::QuotaData) -> Vec<(String, i32, String)> {
    let mut list: Vec<(String, i32, String)> = quota
        .models
        .iter()
        .filter(|m| crate::modules::quota::is_summary_bucket(&m.name))
        .map(|m| {
            (
                m.name.trim().to_ascii_lowercase(),
                m.percentage,
                m.reset_time.trim().to_string(),
            )
        })
        .collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    list
}

/// 将当前账号旧单模型缓存的过低百分比同步对齐至 View Usage 实时分桶，
/// 既完整保留模型名用于权益档位核验，又防止 `load_account()` 时旧单模型缓存压低最新 View Usage 额度。
fn sync_model_caches_to_ls_summary(quota: &mut crate::models::QuotaData) {
    let dq = crate::modules::quota::extract_display_quotas(quota);
    let min_opt = |a: Option<i32>, b: Option<i32>| match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    let g_eff = min_opt(
        dq.gemini_weekly.as_ref().map(|m| m.percentage),
        dq.gemini_5h.as_ref().map(|m| m.percentage),
    );
    let c_eff = min_opt(
        dq.claude_weekly.as_ref().map(|m| m.percentage),
        dq.claude_5h.as_ref().map(|m| m.percentage),
    );

    for m in &mut quota.models {
        let lower = m.name.trim().to_ascii_lowercase();
        if crate::modules::quota::is_summary_bucket(&lower)
            || lower.contains("disabled")
            || lower.contains("sonar")
        {
            continue;
        }
        if lower.contains("gemini") && !lower.contains("image") {
            if let Some(eff) = g_eff {
                if m.percentage < eff {
                    m.percentage = eff;
                    m.reset_time.clear();
                }
            }
        } else if lower.contains("claude")
            || lower.contains("sonnet")
            || lower.contains("opus")
            || lower.contains("gpt")
        {
            if let Some(eff) = c_eff {
                if m.percentage < eff {
                    m.percentage = eff;
                    m.reset_time.clear();
                }
            }
        }
    }
}

fn apply_ls_summary_items_to_account(
    account_id: &str,
    items: &[serde_json::Value],
) -> Option<(bool, Vec<QuotaGroupView>, crate::models::QuotaData)> {
    let target_acc = crate::modules::load_account(account_id).ok()?;
    let mut incoming_buckets: Vec<(String, Option<String>, i32, String)> = Vec::new();
    for g in items {
        let Some(bs) = g.get("buckets").and_then(|v| v.as_array()) else {
            continue;
        };
        for b in bs {
            let Some(bucket_id) = b
                .get("bucketId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(frac) = b.get("remainingFraction").and_then(|v| v.as_f64()) else {
                continue;
            };
            let display_name = b
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let reset_time = b
                .get("resetTime")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pct = crate::modules::quota::fraction_to_percentage(frac);
            incoming_buckets.push((bucket_id.to_string(), display_name, pct, reset_time));
        }
    }
    if incoming_buckets.is_empty() {
        return None;
    }

    let prev_snapshot = target_acc
        .quota
        .as_ref()
        .map(summary_buckets_snapshot)
        .unwrap_or_default();
    let was_stale = target_acc
        .quota
        .as_ref()
        .is_some_and(|q| q.quota_summary_stale);
    let mut next_quota = target_acc.quota.clone().unwrap_or_default();

    for (bucket_id, display_name, pct, reset_time) in incoming_buckets {
        if let Some(existing) = next_quota
            .models
            .iter_mut()
            .find(|m| m.name.eq_ignore_ascii_case(&bucket_id))
        {
            existing.percentage = pct;
            if display_name.is_some() {
                existing.display_name = display_name;
            }
            existing.reset_time = reset_time;
        } else {
            next_quota.add_model(bucket_id, display_name, pct, reset_time);
        }
    }

    let now_ts = chrono::Utc::now().timestamp();
    next_quota.last_updated = now_ts;
    next_quota.quota_summary_stale = false;
    next_quota.quota_summary_updated_at = Some(now_ts);
    sync_model_caches_to_ls_summary(&mut next_quota);
    let next_snapshot = summary_buckets_snapshot(&next_quota);
    let changed = was_stale || next_snapshot != prev_snapshot;

    if changed {
        let _ = crate::modules::update_account_quota(account_id, next_quota.clone());
    }

    let groups = build_quota_groups_from_quota(&next_quota);
    (!groups.is_empty()).then_some((changed, groups, next_quota))
}

/// 当客户端双通道邮箱严格匹配当前激活账号时，同步实时分桶至本地账号（不受客户端自行轮换 refresh_token 阻断）
fn sync_ls_summary_to_verified_account(
    expected_account_id: &str,
    items: &[serde_json::Value],
) -> Option<(Vec<QuotaGroupView>, crate::models::QuotaData)> {
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
        || NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst)
    {
        return None;
    }
    let cur_acc = crate::modules::get_current_account().ok().flatten()?;
    if cur_acc.id != expected_account_id {
        return None;
    }

    let (changed, groups, next_quota) = apply_ls_summary_items_to_account(expected_account_id, items)?;
    if changed {
        events::emit(AppEvent::AccountsChanged);
    }
    Some((groups, next_quota))
}

fn parse_ls_quota_groups(items: &[serde_json::Value]) -> Vec<QuotaGroupView> {
    let now_ts = chrono::Utc::now().timestamp();
    let mut out = Vec::new();
    for g in items {
        let raw_name = g
            .get("displayName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let display_name = if raw_name == "Gemini Models" {
            "Gemini".to_string()
        } else if raw_name.to_ascii_lowercase().starts_with("claude") {
            "Claude".to_string()
        } else {
            raw_name.to_string()
        };
        let description = g
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut buckets = Vec::new();
        if let Some(bs) = g.get("buckets").and_then(|v| v.as_array()) {
            for b in bs {
                let Some(frac) = b.get("remainingFraction").and_then(|v| v.as_f64()) else {
                    continue;
                };
                let window = b
                    .get("window")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let reset_time = b
                    .get("resetTime")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let pct = crate::modules::quota::fraction_to_percentage(frac);
                let kind = if window == "5h" {
                    crate::modules::quota::BucketKind::FiveHour
                } else {
                    crate::modules::quota::BucketKind::Weekly
                };
                let tmp = crate::models::quota::ModelQuota {
                    name: window.clone(),
                    display_name: None,
                    percentage: pct,
                    reset_time,
                };
                let proj = crate::modules::quota::project_bucket(kind, &tmp, now_ts);
                buckets.push(QuotaBucketView {
                    window,
                    remaining_fraction: (proj.percentage as f64 / 100.0).clamp(0.0, 1.0),
                    summary: proj.inline_summary,
                });
            }
        }
        if !display_name.is_empty() && !buckets.is_empty() {
            out.push(QuotaGroupView {
                display_name,
                description,
                buckets,
            });
        }
    }
    out
}

fn build_quota_groups_from_local_account() -> Vec<QuotaGroupView> {
    let Ok(Some(acc)) = crate::modules::get_current_account() else {
        return Vec::new();
    };
    let Some(quota) = acc.quota else {
        return Vec::new();
    };
    build_quota_groups_from_quota(&quota)
}

fn build_quota_groups_from_quota(quota: &crate::models::QuotaData) -> Vec<QuotaGroupView> {
    let now_ts = chrono::Utc::now().timestamp();
    let dq = crate::modules::quota::extract_display_quotas(quota);
    let mut groups = Vec::new();

    let push_group = |groups: &mut Vec<QuotaGroupView>,
                      title: &str,
                      desc: &str,
                      q_5h: Option<&crate::models::quota::ModelQuota>,
                      q_wk: Option<&crate::models::quota::ModelQuota>| {
        let mut buckets = Vec::new();
        if let Some(m) = q_5h {
            let proj = crate::modules::quota::project_bucket(
                crate::modules::quota::BucketKind::FiveHour,
                m,
                now_ts,
            );
            buckets.push(QuotaBucketView {
                window: "5h".to_string(),
                remaining_fraction: (proj.percentage as f64 / 100.0).clamp(0.0, 1.0),
                summary: proj.inline_summary,
            });
        }
        if let Some(m) = q_wk {
            let proj = crate::modules::quota::project_bucket(
                crate::modules::quota::BucketKind::Weekly,
                m,
                now_ts,
            );
            buckets.push(QuotaBucketView {
                window: "weekly".to_string(),
                remaining_fraction: (proj.percentage as f64 / 100.0).clamp(0.0, 1.0),
                summary: proj.inline_summary,
            });
        }
        if !buckets.is_empty() {
            groups.push(QuotaGroupView {
                display_name: title.to_string(),
                description: desc.to_string(),
                buckets,
            });
        }
    };

    push_group(
        &mut groups,
        "Gemini",
        "gemini flash pro neon carbon hydrogen argon",
        dq.gemini_5h.as_ref(),
        dq.gemini_weekly.as_ref(),
    );
    push_group(
        &mut groups,
        "Claude",
        "claude sonnet opus gpt",
        dq.claude_5h.as_ref(),
        dq.claude_weekly.as_ref(),
    );

    groups
}

// ======================= 账号列表投影（供给右侧换号胶囊） =======================

fn project_capsule_account_quotas(
    quota: Option<&crate::models::QuotaData>,
) -> (Option<i32>, Option<i32>, Option<i32>, Option<i32>) {
    let now_ts = chrono::Utc::now().timestamp();
    match quota {
        Some(q) => {
            let dq = crate::modules::quota::extract_display_quotas(q);
            (
                dq.gemini_weekly.as_ref().map(|m| {
                    crate::modules::quota::project_bucket(
                        crate::modules::quota::BucketKind::Weekly,
                        m,
                        now_ts,
                    )
                    .percentage
                }),
                dq.gemini_5h.as_ref().map(|m| {
                    crate::modules::quota::project_bucket(
                        crate::modules::quota::BucketKind::FiveHour,
                        m,
                        now_ts,
                    )
                    .percentage
                }),
                dq.claude_weekly.as_ref().map(|m| {
                    crate::modules::quota::project_bucket(
                        crate::modules::quota::BucketKind::Weekly,
                        m,
                        now_ts,
                    )
                    .percentage
                }),
                dq.claude_5h.as_ref().map(|m| {
                    crate::modules::quota::project_bucket(
                        crate::modules::quota::BucketKind::FiveHour,
                        m,
                        now_ts,
                    )
                    .percentage
                }),
            )
        }
        None => (None, None, None, None),
    }
}

fn format_capsule_group_tip(
    h5: Option<&crate::models::quota::ModelQuota>,
    wk: Option<&crate::models::quota::ModelQuota>,
    now_ts: i64,
) -> String {
    let mut parts = Vec::new();
    if let Some(m) = wk {
        parts.push(
            crate::modules::quota::project_bucket(
                crate::modules::quota::BucketKind::Weekly,
                m,
                now_ts,
            )
            .inline_summary,
        );
    }
    if let Some(m) = h5 {
        parts.push(
            crate::modules::quota::project_bucket(
                crate::modules::quota::BucketKind::FiveHour,
                m,
                now_ts,
            )
            .inline_summary,
        );
    }
    if parts.is_empty() {
        "暂无额度数据".to_string()
    } else {
        parts.join(" / ")
    }
}

fn build_capsule_accounts() -> Vec<CapsuleAccountItem> {
    let accounts = crate::modules::list_accounts().unwrap_or_default();
    let label_states = crate::modules::quota::resolve_account_label_states(&accounts);
    let current_id = crate::modules::get_current_account_id()
        .ok()
        .flatten()
        .unwrap_or_default();
    let now_ts = chrono::Utc::now().timestamp();

    accounts
        .into_iter()
        .filter(|acc| acc.enabled || acc.id == current_id)
        .map(|acc| {
            let (badge, badge_verified) = label_states
                .get(&acc.id)
                .map(|st| (st.display_label.clone(), st.verified))
                .unwrap_or_else(|| ("Free".to_string(), true));

            let (gemini_weekly_pct, gemini_5h_pct, claude_weekly_pct, claude_5h_pct) =
                project_capsule_account_quotas(acc.quota.as_ref());
            let (gemini_tip, claude_tip) = match acc.quota.as_ref() {
                Some(q) => {
                    let dq = crate::modules::quota::extract_display_quotas(q);
                    (
                        format_capsule_group_tip(dq.gemini_5h.as_ref(), dq.gemini_weekly.as_ref(), now_ts),
                        format_capsule_group_tip(dq.claude_5h.as_ref(), dq.claude_weekly.as_ref(), now_ts),
                    )
                }
                None => ("暂无额度数据".to_string(), "暂无额度数据".to_string()),
            };
            let is_current = acc.id == current_id;
            let health_state =
                crate::modules::quota::resolve_account_health_state(&acc, is_current)
                    .code()
                    .to_string();
            CapsuleAccountItem {
                id: acc.id,
                email: acc.email,
                badge,
                badge_verified,
                is_current,
                health_state,
                gemini_weekly_pct,
                gemini_5h_pct,
                claude_weekly_pct,
                claude_5h_pct,
                gemini_tip,
                claude_tip,
            }
        })
        .collect()
}

// ======================= CDP 目标发现与双向连接 =======================

#[derive(Debug, Deserialize)]
struct CdpTarget {
    id: String,
    #[serde(rename = "type")]
    target_type: String,
    url: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

fn read_devtools_port() -> Option<u16> {
    let appdata = std::env::var("APPDATA").ok()?;
    let port_file = PathBuf::from(appdata)
        .join("Antigravity")
        .join("DevToolsActivePort");
    let text = fs::read_to_string(port_file).ok()?;
    text.lines().next()?.trim().parse::<u16>().ok()
}

async fn discover_cdp_pages() -> Result<Vec<CdpTarget>, String> {
    let port = read_devtools_port()
        .ok_or_else(|| "未检测到 Antigravity 调试端口（请重开客户端生效）".to_string())?;
    let client = crate::utils::http::loopback_client();
    let url = format!("http://127.0.0.1:{}/json/list", port);
    let targets: Vec<CdpTarget> = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("连接 CDP 端口 {} 失败: {}", port, e))?
        .json()
        .await
        .map_err(|e| format!("解析 CDP 列表失败: {}", e))?;

    Ok(targets
        .into_iter()
        .filter(|t| {
            t.target_type == "page"
                && t.ws_url.as_deref().is_some_and(|u| u.starts_with("ws://127.0.0.1:"))
                && t.url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("http://127.0.0.1:") || u.starts_with("https://127.0.0.1:"))
        })
        .collect())
}

#[derive(Clone)]
struct PageWorkerHandle {
    cmd_tx: mpsc::UnboundedSender<String>,
    state_rx: Arc<Mutex<PageBridgeState>>,
    closed: Arc<AtomicBool>,
}

#[derive(Default)]
struct PageBridgeState {
    last_payload_json: String,
    last_path: String,
    pending_responses: HashMap<u64, tokio::sync::oneshot::Sender<serde_json::Value>>,
    /// 通过 CDP Network.requestWillBeSent 捕获的本机同源鉴权头（绕过前端闭包缓存 fetch 限制）
    captured_headers: HashMap<String, String>,
    headers_dirty: bool,
    /// 跟踪中的同源 RetrieveUserQuotaSummary 请求 requestId -> url
    tracked_quota_requests: HashMap<String, String>,
    /// Page.addScriptToEvaluateOnNewDocument 注册 ID（退出时移除）
    new_doc_script_id: Option<String>,
}

static NEXT_CDP_ID: AtomicU64 = AtomicU64::new(1);

fn capture_same_origin_request_headers(
    state_rx: &Arc<Mutex<PageBridgeState>>,
    params: &serde_json::Value,
) {
    let Some(url) = params.pointer("/request/url").and_then(|v| v.as_str()) else {
        return;
    };
    let is_local = url.starts_with("http://127.0.0.1:")
        || url.starts_with("https://127.0.0.1:")
        || url.starts_with("http://localhost:")
        || url.starts_with("https://localhost:");
    if !is_local || (!url.contains("/exa.") && !url.contains("/product.")) {
        return;
    }

    let mut got_new_header = false;
    if let Ok(mut st) = state_rx.lock() {
        if let Some(hdrs) = params.pointer("/request/headers").and_then(|v| v.as_object()) {
            for (k, v) in hdrs {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "x-codeium-csrf-token" | "x-antigravity-csrf-token" | "authorization"
                ) {
                    if let Some(val) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        let changed = st.captured_headers.get(&kl).map(String::as_str) != Some(val);
                        if changed {
                            st.captured_headers.insert(kl, val.to_string());
                            st.headers_dirty = true;
                            got_new_header = true;
                        }
                    }
                }
            }
        }
        if url
            .to_ascii_lowercase()
            .contains("retrieveuserquotasummary")
        {
            if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                if st.tracked_quota_requests.len() >= 24 {
                    st.tracked_quota_requests.clear();
                }
                st.tracked_quota_requests
                    .insert(req_id.to_string(), url.to_string());
            }
        }
    }

    if got_new_header {
        wake_capsule_now();
    }
}

fn spawn_passive_quota_body_fetch(handle: PageWorkerHandle, request_id: String) {
    tokio::spawn(async move {
        let Some(resp) = cdp_call_with_timeout(
            &handle,
            "Network.getResponseBody",
            serde_json::json!({ "requestId": request_id }),
            Duration::from_millis(1500),
        )
        .await
        else {
            return;
        };
        let Some(body_str) = resp.pointer("/result/body").and_then(|v| v.as_str()) else {
            return;
        };
        let is_b64 = resp
            .pointer("/result/base64Encoded")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let parsed: serde_json::Value = if is_b64 {
            use base64::Engine;
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(body_str) else {
                return;
            };
            let Ok(v) = serde_json::from_slice(&bytes) else {
                return;
            };
            v
        } else {
            let Ok(v) = serde_json::from_str(body_str) else {
                return;
            };
            v
        };

        if let Some(items) = extract_quota_groups_array(Some(&parsed)).cloned() {
            if !items.is_empty() {
                if let Ok(mut guard) = PASSIVE_LS_QUOTA_PUSH.get_or_init(|| Mutex::new(None)).lock()
                {
                    *guard = Some((Instant::now(), items));
                }
                if let Ok(mut guard) = LS_QUOTA_CACHE.get_or_init(|| Mutex::new(None)).lock() {
                    *guard = None;
                }
                wake_capsule_now();
            }
        }
    });
}

async fn spawn_page_worker(ws_url: String) -> Result<PageWorkerHandle, String> {
    let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| format!("WebSocket 连接失败: {}", e))?;
    let (mut write, mut read) = ws_stream.split();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    let state = Arc::new(Mutex::new(PageBridgeState::default()));
    let closed = Arc::new(AtomicBool::new(false));

    let handle = PageWorkerHandle {
        cmd_tx,
        state_rx: state.clone(),
        closed: closed.clone(),
    };

    let closed_w = closed.clone();
    tokio::spawn(async move {
        while let Some(text) = cmd_rx.recv().await {
            if write.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        closed_w.store(true, Ordering::SeqCst);
    });

    let handle_for_read = handle.clone();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = read.next().await {
            if let Message::Text(txt) = msg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(txt.as_str()) {
                    if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                        if let Ok(mut st) = handle_for_read.state_rx.lock() {
                            if let Some(tx) = st.pending_responses.remove(&id) {
                                let _ = tx.send(val);
                            }
                        }
                    } else if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
                        match method {
                            "Runtime.bindingCalled" => {
                                let name = val.pointer("/params/name").and_then(|v| v.as_str());
                                let payload =
                                    val.pointer("/params/payload").and_then(|v| v.as_str());
                                if name == Some(BINDING_NAME) {
                                    if let Some(raw_payload) = payload {
                                        handle_bridge_event(raw_payload.to_string());
                                    }
                                }
                            }
                            "Network.requestWillBeSent" => {
                                if let Some(params) = val.get("params") {
                                    capture_same_origin_request_headers(
                                        &handle_for_read.state_rx,
                                        params,
                                    );
                                }
                            }
                            "Network.loadingFinished" => {
                                if let Some(req_id) =
                                    val.pointer("/params/requestId").and_then(|v| v.as_str())
                                {
                                    let tracked = handle_for_read
                                        .state_rx
                                        .lock()
                                        .ok()
                                        .and_then(|mut st| st.tracked_quota_requests.remove(req_id))
                                        .is_some();
                                    if tracked {
                                        spawn_passive_quota_body_fetch(
                                            handle_for_read.clone(),
                                            req_id.to_string(),
                                        );
                                    }
                                }
                            }
                            "Network.loadingFailed" => {
                                if let Some(req_id) =
                                    val.pointer("/params/requestId").and_then(|v| v.as_str())
                                {
                                    if let Ok(mut st) = handle_for_read.state_rx.lock() {
                                        st.tracked_quota_requests.remove(req_id);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        handle_for_read.closed.store(true, Ordering::SeqCst);
    });

    // 初始化 CDP 双向通道：Runtime 事件 + __agyKitBridge + 轻量同源 Network 只读监听 + 页面刷新抢先注入
    let _ = cdp_call(&handle, "Runtime.enable", serde_json::json!({})).await;
    let _ = cdp_call(
        &handle,
        "Runtime.addBinding",
        serde_json::json!({ "name": BINDING_NAME }),
    )
    .await;
    let _ = cdp_call(
        &handle,
        "Network.enable",
        serde_json::json!({
            "maxTotalBufferSize": 1_048_576,
            "maxResourceBufferSize": 262_144
        }),
    )
    .await;
    let _ = cdp_call(&handle, "Page.enable", serde_json::json!({})).await;
    if let Some(resp) = cdp_call(
        &handle,
        "Page.addScriptToEvaluateOnNewDocument",
        serde_json::json!({ "source": SAME_ORIGIN_RPC_JS }),
    )
    .await
    {
        if let Some(script_id) = resp.pointer("/result/identifier").and_then(|v| v.as_str()) {
            if let Ok(mut st) = handle.state_rx.lock() {
                st.new_doc_script_id = Some(script_id.to_string());
            }
        }
    }
    let _ = cdp_eval(&handle, SAME_ORIGIN_RPC_JS).await;
    let _ = cdp_eval(&handle, CLEAN_UPGRADE_PROMO_JS).await;

    Ok(handle)
}

async fn cdp_call(
    handle: &PageWorkerHandle,
    method: &str,
    params: serde_json::Value,
) -> Option<serde_json::Value> {
    cdp_call_with_timeout(handle, method, params, Duration::from_secs(3)).await
}

async fn cdp_call_with_timeout(
    handle: &PageWorkerHandle,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Option<serde_json::Value> {
    if handle.closed.load(Ordering::SeqCst) {
        return None;
    }
    let id = NEXT_CDP_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Ok(mut st) = handle.state_rx.lock() {
        st.pending_responses.insert(id, tx);
    }
    let req = serde_json::json!({
        "id": id,
        "method": method,
        "params": params
    });
    if handle.cmd_tx.send(req.to_string()).is_err() {
        return None;
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(val)) => Some(val),
        _ => {
            if let Ok(mut st) = handle.state_rx.lock() {
                st.pending_responses.remove(&id);
            }
            None
        }
    }
}

async fn cdp_eval(handle: &PageWorkerHandle, expression: &str) -> Option<serde_json::Value> {
    let resp = cdp_call(
        handle,
        "Runtime.evaluate",
        serde_json::json!({
            "expression": expression,
            "returnByValue": true
        }),
    )
    .await?;
    resp.pointer("/result/result/value").cloned()
}

async fn cdp_eval_async_with_timeout(
    handle: &PageWorkerHandle,
    expression: &str,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let resp = cdp_call_with_timeout(
        handle,
        "Runtime.evaluate",
        serde_json::json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true
        }),
        timeout,
    )
    .await?;
    resp.pointer("/result/result/value").cloned()
}

fn handle_bridge_event(raw_payload: String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_payload) else {
        return;
    };
    let action = val
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match action {
        "switch_account" => {
            let Some(account_id) = val
                .get("accountId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return;
            };
            crate::service::spawn(async move {
                crate::modules::logger::log_info(&format!(
                    "[Capsule] 收到输入框底栏换号指令: account_id={}",
                    account_id
                ));
                match crate::service::perform_switch_account_internal(
                    account_id,
                    None,
                    crate::service::SwitchTriggerSource::Capsule,
                )
                .await
                {
                    Ok(acc) => {
                        crate::modules::logger::log_info(&format!(
                            "[Capsule] 底栏换号成功: {}",
                            acc.email
                        ));
                        events::emit(AppEvent::AccountsChanged);
                    }
                    Err(err) => {
                        crate::modules::logger::log_warn(&format!(
                            "[Capsule] 底栏换号失败: {}",
                            err
                        ));
                        publish_switch_notice(false, format!("✕ 切号失败: {}", err));
                    }
                }
            });
        }
        "open_main_window" => {
            events::emit(AppEvent::ShowMainWindow);
        }
        _ => {}
    }
}

async fn cdp_eval_with_timeout(
    handle: &PageWorkerHandle,
    expression: &str,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let resp = cdp_call_with_timeout(
        handle,
        "Runtime.evaluate",
        serde_json::json!({
            "expression": expression,
            "returnByValue": true
        }),
        timeout,
    )
    .await?;
    resp.pointer("/result/result/value").cloned()
}

async fn dispose_page_dom_only(w: &PageWorkerHandle) {
    let _ = cdp_eval_with_timeout(
        w,
        "(() => { try { globalThis.__agyKitDeck?.dispose?.(); } catch {} try { document.getElementById('agykit-capsule-host')?.remove(); } catch {} return true; })()",
        Duration::from_millis(450),
    )
    .await;
}

async fn full_cleanup_page_worker(w: &PageWorkerHandle) {
    let _ = cdp_eval_with_timeout(w, FORCE_UNINSTALL_ALL_JS, Duration::from_millis(500)).await;
    let script_id = w
        .state_rx
        .lock()
        .ok()
        .and_then(|mut st| st.new_doc_script_id.take());
    if let Some(id) = script_id {
        let _ = cdp_call_with_timeout(
            w,
            "Page.removeScriptToEvaluateOnNewDocument",
            serde_json::json!({ "identifier": id }),
            Duration::from_millis(250),
        )
        .await;
    }
    let _ = cdp_call_with_timeout(
        w,
        "Network.disable",
        serde_json::json!({}),
        Duration::from_millis(250),
    )
    .await;
    let _ = cdp_call_with_timeout(
        w,
        "Runtime.removeBinding",
        serde_json::json!({ "name": BINDING_NAME }),
        Duration::from_millis(250),
    )
    .await;
}

fn sync_live_workers_registry(workers: &HashMap<String, PageWorkerHandle>) {
    if let Ok(mut reg) = LIVE_PAGE_WORKERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        *reg = workers.clone();
    }
}

/// 启动后台常驻本地只读 CDP 桥接与底栏胶囊服务（与底栏 DOM UI 开关彻底解耦）
pub fn start_capsule_service() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    crate::service::spawn(async move {
        let (bundle_code, bundle_hash) = build_bundle();
        let owner = owner_ts();
        let re_conv = regex::Regex::new(r"/c/([0-9a-fA-F-]{36})").expect("valid conv regex");
        let mut workers: HashMap<String, PageWorkerHandle> = HashMap::new();
        let mut last_conv_fp = String::new();

        loop {
            if SHUTDOWN_FLAG.load(Ordering::SeqCst) {
                clear_active_worker_ref();
                let drained: Vec<PageWorkerHandle> = workers.drain().map(|(_, w)| w).collect();
                sync_live_workers_registry(&workers);
                let cleanup_futs = drained.iter().map(full_cleanup_page_worker);
                futures_util::future::join_all(cleanup_futs).await;
                mark_capsule_shutdown_done();
                break;
            }

            let cfg = crate::modules::config::get_user_config();
            let ui_capsule_enabled = cfg.capsule_enabled;

            // 先消费 DISPOSE_REQUESTED：仅卸载底栏 DOM UI，保留升级项屏蔽与后台只读 CDP 桥接
            let dispose_now = DISPOSE_REQUESTED.swap(false, Ordering::SeqCst);
            if (dispose_now || !ui_capsule_enabled) && !workers.is_empty() {
                let dom_futs = workers.values().map(dispose_page_dom_only);
                futures_util::future::join_all(dom_futs).await;
                for w in workers.values() {
                    if let Ok(mut st) = w.state_rx.lock() {
                        st.last_payload_json.clear();
                    }
                }
            }

            // 清理已断开的页面连接
            workers.retain(|_, w| !w.closed.load(Ordering::SeqCst));
            sync_live_workers_registry(&workers);

            match discover_cdp_pages().await {
                Ok(pages) if !pages.is_empty() => {
                    let active_ids: HashSet<String> = pages.iter().map(|p| p.id.clone()).collect();
                    workers.retain(|id, _| active_ids.contains(id));

                    for page in &pages {
                        if !workers.contains_key(&page.id) {
                            if let Some(ref ws_url) = page.ws_url {
                                if let Ok(w) = spawn_page_worker(ws_url.clone()).await {
                                    workers.insert(page.id.clone(), w);
                                }
                            }
                        }
                    }
                    sync_live_workers_registry(&workers);

                    let any_worker = workers.values().next();
                    if let Ok(mut guard) = ACTIVE_WORKER_REF
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                    {
                        *guard = any_worker.cloned();
                    }

                    let quota_groups =
                        fetch_quota_groups_dual_source(any_worker, &last_conv_fp).await;
                    let accounts = if ui_capsule_enabled {
                        build_capsule_accounts()
                    } else {
                        Vec::new()
                    };
                    let avg_tps_1h = if ui_capsule_enabled {
                        read_global_avg_tps_1h_cached().await
                    } else {
                        0.0
                    };
                    let switching =
                        crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0;
                    let switch_notice = current_switch_notice();
                    let mut attached_count = 0usize;
                    let mut any_update_btn = false;
                    let mut any_busy = switching || NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst);

                    for page in pages {
                        if SHUTDOWN_FLAG.load(Ordering::SeqCst) {
                            break;
                        }
                        let Some(worker) = workers.get(&page.id) else {
                            continue;
                        };
                        let _ = cdp_eval(worker, SAME_ORIGIN_RPC_JS).await;
                        sync_captured_headers_to_page(worker).await;
                        // 持续保活并挂载无痕 Upgrade 推广项屏蔽（不受底栏胶囊开关限制）
                        let _ = cdp_eval(worker, CLEAN_UPGRADE_PROMO_JS).await;

                        // 轻量只读页面态探针（不依赖底栏 DOM 注入）
                        let Some(probe) = cdp_eval(worker, PROBE_PAGE_STATE_JS).await else {
                            continue;
                        };
                        let path = probe
                            .get("path")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let search = probe
                            .get("search")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let has_footer = probe
                            .get("hasFooter")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        if probe
                            .get("hasUpdateButton")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false)
                        {
                            any_update_btn = true;
                        }
                        if probe
                            .get("isRunning")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false)
                            || probe
                                .get("hasInputDraft")
                                .and_then(|x| x.as_bool())
                                .unwrap_or(false)
                        {
                            any_busy = true;
                        }

                        if !path.is_empty() {
                            record_last_active_page(&path, &search);
                        }
                        advance_pending_switch_resume(worker, &path, has_footer).await;

                        let conv_id = re_conv
                            .captures(&path)
                            .and_then(|c| c.get(1))
                            .map(|m| m.as_str())
                            .unwrap_or("");
                        let (conv_fp, conv_snap) = read_conversation_snapshot_async(conv_id).await;
                        if !conv_fp.is_empty() {
                            last_conv_fp = format!("{}:{}", conv_id, conv_fp);
                        }

                        if !ui_capsule_enabled || !has_footer {
                            continue;
                        }

                        let state_expr =
                            format!("globalThis.__agyKitDeck?.readState({})??null", owner);
                        let page_state = cdp_eval(worker, &state_expr).await;
                        let needs_install = match &page_state {
                            Some(v) => {
                                v.get("owner").and_then(|x| x.as_u64()) != Some(owner)
                                    || v.get("hash").and_then(|x| x.as_str())
                                        != Some(bundle_hash.as_str())
                            }
                            None => true,
                        };
                        if needs_install {
                            let _ = cdp_eval(worker, &bundle_code).await;
                            if let Ok(mut st) = worker.state_rx.lock() {
                                st.last_payload_json.clear();
                            }
                        }

                        let payload = CapsulePayload {
                            conv: conv_snap,
                            avg_tps_1h,
                            quota_groups: quota_groups.clone(),
                            accounts: accounts.clone(),
                            switching,
                            switch_notice: switch_notice.clone(),
                        };
                        let Ok(payload_json) = serde_json::to_string(&payload) else {
                            continue;
                        };

                        let should_push = worker
                            .state_rx
                            .lock()
                            .map(|s| s.last_payload_json != payload_json || s.last_path != path)
                            .unwrap_or(true);

                        if should_push {
                            let apply_expr = format!(
                                "globalThis.__agyKitDeck?.apply({},{},{})??false",
                                payload_json,
                                serde_json::to_string(&path).unwrap_or_else(|_| "\"\"".to_string()),
                                owner
                            );
                            if let Some(serde_json::Value::Bool(true)) =
                                cdp_eval(worker, &apply_expr).await
                            {
                                if let Ok(mut st) = worker.state_rx.lock() {
                                    st.last_payload_json = payload_json;
                                    st.last_path = path;
                                }
                                attached_count += 1;
                            }
                        } else {
                            // 即使数据未变化，每轮也刷新前端看门狗心跳时间戳
                            let touch_expr =
                                format!("globalThis.__agyKitDeck?.touch?.({})??false", owner);
                            let _ = cdp_eval(worker, &touch_expr).await;
                            attached_count += 1;
                        }
                    }

                    UPDATE_READY.store(any_update_btn, Ordering::SeqCst);

                    // 空闲自动更新：检测到官方 Restart to Update → 按钮且连续空闲 >= 30s 自动点击更新
                    let has_pending_resume = PENDING_SWITCH_RESUME
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                        .ok()
                        .is_some_and(|g| g.is_some());
                    let is_idle_now = any_update_btn && !any_busy && !has_pending_resume;
                    if cfg.auto_update_on_idle && is_idle_now {
                        let should_fire = IDLE_UPDATE_STATE
                            .get_or_init(|| Mutex::new(IdleUpdateState::default()))
                            .lock()
                            .map(|mut st| {
                                if st
                                    .last_triggered
                                    .is_some_and(|t| t.elapsed() < AUTO_UPDATE_TRIGGER_COOLDOWN)
                                {
                                    return false;
                                }
                                let since = st.idle_since.get_or_insert_with(Instant::now);
                                if since.elapsed() >= AUTO_UPDATE_IDLE_THRESHOLD {
                                    st.last_triggered = Some(Instant::now());
                                    st.idle_since = None;
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if should_fire {
                            crate::service::spawn(async {
                                match trigger_official_update_restart().await {
                                    Ok(msg) => {
                                        crate::modules::telegram::notify_if_enabled(format!(
                                            "🔄 客户端空闲，已自动执行更新：{}",
                                            msg
                                        ));
                                    }
                                    Err(err) => {
                                        crate::modules::logger::log_warn(&format!(
                                            "[Update] 空闲自动更新触发未成功: {}",
                                            err
                                        ));
                                    }
                                }
                            });
                        }
                    } else if let Ok(mut st) = IDLE_UPDATE_STATE
                        .get_or_init(|| Mutex::new(IdleUpdateState::default()))
                        .lock()
                    {
                        st.idle_since = None;
                    }

                    set_runtime_state(
                        true,
                        attached_count,
                        if !ui_capsule_enabled {
                            "后台面板桥接在线（底栏 UI 已隐藏）".to_string()
                        } else if attached_count > 0 {
                            format!("已挂载到 {} 个 Antigravity 窗口", attached_count)
                        } else {
                            "已连接 Antigravity，等待进入对话界面".to_string()
                        },
                    );
                }
                Ok(_) => {
                    workers.clear();
                    sync_live_workers_registry(&workers);
                    clear_active_worker_ref();
                    UPDATE_READY.store(false, Ordering::SeqCst);
                    set_runtime_state(false, 0, "等待 Antigravity 渲染窗口就绪");
                }
                Err(err) => {
                    workers.clear();
                    sync_live_workers_registry(&workers);
                    clear_active_worker_ref();
                    UPDATE_READY.store(false, Ordering::SeqCst);
                    set_runtime_state(false, 0, err);
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = capsule_wake_notify().notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, QuotaData, TokenData};

    fn make_account(
        id: &str,
        tier: Option<&str>,
        has_paid_pro_lock: Option<bool>,
        model_names: &[&str],
    ) -> Account {
        let token = TokenData::new(
            "access".to_string(),
            "refresh".to_string(),
            3600,
            Some(format!("{id}@example.com")),
            None,
            None,
        );
        let mut acc = Account::new(id.to_string(), format!("{id}@example.com"), token);
        let mut quota = QuotaData::new();
        quota.subscription_tier = tier.map(str::to_string);
        quota.has_paid_pro_lock = has_paid_pro_lock;
        for &name in model_names {
            quota.add_model(name.to_string(), None, 95, "2026-12-01T00:00:00Z".to_string());
        }
        acc.quota = Some(quota);
        acc
    }

    #[test]
    fn resolve_badge_distinguishes_pixel_edu_and_free_via_dual_layer_rules() {
        // Pixel（哪怕未来某款新模型因 Ultra 独占被禁用，has_paid_pro_lock 仍为 Some(false)）
        let pixel = make_account(
            "pixel-1",
            Some("g1-pro-tier"),
            Some(false),
            &[
                "gemini-weekly",
                "gemini-5h",
                "gemini-4-neon-high",
                "gemini-4-carbon-medium",
                "gemini-4-hydrogen-high",
                "gemini-4-hydrogen-sonar",
                "claude-opus-5-5-high",
            ],
        );

        // Edu（已开放 Gemini 4 Hydrogen，但含 Paid Pro 锁定项且模型代际/系列少于 Pixel）
        let edu_with_hydrogen = make_account(
            "edu-1",
            Some("g1-pro-tier"),
            None, // 模拟离线历史缓存尚未记录 has_paid_pro_lock，通过跨账号模型优劣对比识别
            &[
                "gemini-weekly",
                "gemini-5h",
                "gemini-3.8-flash-high",
                "gemini-4-hydrogen-high",
                "gemini-4-hydrogen-sonar",
                "claude-opus-4-6-thinking",
                "claude-sonnet-4-6",
            ],
        );

        // Free（含 gemini-4-hydrogen-high，无 5h 分桶）
        let free = make_account(
            "free-1",
            Some("free-tier"),
            Some(true),
            &[
                "gemini-3.8-flash-high",
                "gemini-4-hydrogen-high",
                "claude-sonnet-4-6",
            ],
        );

        let badges = crate::modules::quota::resolve_account_badges(&[
            pixel.clone(),
            edu_with_hydrogen.clone(),
            free.clone(),
        ]);
        assert_eq!(badges.get("pixel-1").map(String::as_str), Some("Pixel"));
        assert_eq!(badges.get("edu-1").map(String::as_str), Some("Edu"));
        assert_eq!(badges.get("free-1").map(String::as_str), Some("Free"));

        // 手动选择标签与红绿核验测试（Ultra / Pro / Pixel / Edu / Free）
        let mut custom_pro = pixel.clone();
        custom_pro.id = "pro-ok".to_string();
        custom_pro.custom_label = Some("Pro".to_string());

        let mut downgraded_pixel = free.clone();
        downgraded_pixel.id = "pixel-expired".to_string();
        downgraded_pixel.custom_label = Some("Pixel".to_string());

        let mut ultra_acc = make_account(
            "ultra-ok",
            Some("g1-ultra-tier"),
            Some(false),
            &["gemini-weekly", "gemini-5h", "gemini-4-neon-high"],
        );
        ultra_acc.custom_label = Some("Ultra".to_string());

        let states = crate::modules::quota::resolve_account_label_states(&[
            custom_pro,
            downgraded_pixel,
            ultra_acc,
        ]);
        assert_eq!(states["pro-ok"].display_label, "Pro");
        assert!(states["pro-ok"].verified);
        assert_eq!(states["pixel-expired"].display_label, "Pixel");
        assert!(!states["pixel-expired"].verified);
        assert_eq!(states["ultra-ok"].display_label, "Ultra");
        assert!(states["ultra-ok"].verified);

        // 单账号场景：列表里只有 1 个 Edu 账号时，依靠第一层 has_paid_pro_lock 依然准确判为 Edu
        let solo_edu = make_account(
            "solo-edu",
            Some("g1-pro-tier"),
            Some(true),
            &[
                "gemini-weekly",
                "gemini-5h",
                "gemini-4-hydrogen-high",
                "claude-sonnet-4-6",
            ],
        );
        let solo_badges = crate::modules::quota::resolve_account_badges(&[solo_edu]);
        assert_eq!(solo_badges.get("solo-edu").map(String::as_str), Some("Edu"));
    }

    #[test]
    fn reconcile_summary_buckets_fixes_false_100_claude_weekly() {
        let mut quota = QuotaData::new();
        quota.last_updated = 1_795_570_026; // 2026-11-25T01:27:06Z
        quota.add_model("3p-weekly".into(), None, 100, String::new());
        quota.add_model("3p-5h".into(), None, 100, String::new());
        quota.add_model(
            "claude-opus-5-5-high".into(),
            None,
            0,
            "2026-11-26T02:57:02Z".into(),
        );
        crate::modules::quota::reconcile_summary_buckets_with_models(&mut quota);

        let dq = crate::modules::quota::extract_display_quotas(&quota);
        let wk = dq.claude_weekly.expect("claude weekly bucket");
        assert_eq!(wk.percentage, 0);
        assert_eq!(wk.reset_time, "2026-11-26T02:57:02Z");
        assert_eq!(dq.claude_5h.expect("claude 5h bucket").percentage, 100);
    }

    #[test]
    fn local_quota_groups_no_longer_emit_standalone_argon_group() {
        let mut quota = QuotaData::new();
        quota.add_model("gemini-weekly".into(), None, 98, String::new());
        quota.add_model("gemini-5h".into(), None, 95, String::new());
        quota.add_model("gemini-4-argon-medium".into(), None, 95, String::new());
        quota.add_model("3p-weekly".into(), None, 54, String::new());
        quota.add_model("3p-5h".into(), None, 100, String::new());

        let groups = build_quota_groups_from_quota(&quota);
        let names: Vec<_> = groups.iter().map(|g| g.display_name.as_str()).collect();
        assert_eq!(names, vec!["Gemini", "Claude"]);
        let claude = groups.iter().find(|g| g.display_name == "Claude").unwrap();
        assert!(claude.buckets.iter().any(|b| b.window == "5h" && (b.remaining_fraction - 1.0).abs() < 1e-6));
        assert!(claude.buckets.iter().any(|b| b.window == "weekly" && (b.remaining_fraction - 0.54).abs() < 1e-6));
    }

    #[test]
    fn aggregate_gen_rows_computes_compacted_total_context() {
        let rows = vec![
            ParsedGenRow {
                context_tokens: 240_000,
                max_context_tokens: 512_000,
                checkpoint_step_idx: 0,
                gen_tokens: 1_000,
                ttft_sec: Some(2.0),
                stream_sec: Some(8.0),
            },
            // 偶发中断的 0 上下文行，不应干扰总量累计
            ParsedGenRow {
                context_tokens: 0,
                max_context_tokens: 512_000,
                checkpoint_step_idx: 0,
                gen_tokens: 0,
                ttft_sec: None,
                stream_sec: None,
            },
            // 第 1 次压缩后回到 20K（释放 220K）
            ParsedGenRow {
                context_tokens: 20_000,
                max_context_tokens: 512_000,
                checkpoint_step_idx: 223,
                gen_tokens: 500,
                ttft_sec: Some(1.0),
                stream_sec: Some(4.0),
            },
            // 继续对话至 50K
            ParsedGenRow {
                context_tokens: 50_000,
                max_context_tokens: 512_000,
                checkpoint_step_idx: 223,
                gen_tokens: 900,
                ttft_sec: Some(1.0),
                stream_sec: Some(9.0),
            },
        ];
        let snap = aggregate_gen_rows_snapshot(&rows, 1);
        assert_eq!(snap.compact_count, 1);
        assert_eq!(snap.context_tokens, 50_000);
        assert_eq!(snap.max_context_tokens, 512_000);
        assert_eq!(snap.total_context_tokens, 270_000);
        assert!((snap.last_tps - 90.0).abs() < 1e-6);
    }

    #[test]
    fn compute_weighted_tps_filters_to_recent_hour() {
        let samples = vec![
            (1000.0, 5_000, 10.0), // 超出 1h 窗口，应忽略
            (4600.0, 1_000, 10.0), // 窗口内：1000 tok / 10s
            (5000.0, 2_000, 10.0), // 窗口内：2000 tok / 10s
        ];
        // 加权平均 (1000 + 2000) / (10 + 10) = 150.0 tok/s
        assert!((compute_weighted_tps(&samples, 4000.0) - 150.0).abs() < 1e-6);
        assert_eq!(compute_weighted_tps(&samples, 6000.0), 0.0);
    }

    #[test]
    fn ls_quota_identity_guard_blocks_stale_account_pollution() {
        // 即使没有 fetchHttpStatus==200，只要客户端已认证邮箱对齐即放行（彻底解除 FetchUserInfo 硬门禁死锁）
        let aligned = serde_json::json!({
            "authStatus": { "userInfo": { "email": "active@gmail.com" } },
            "userStatus": { "accountEmail": "active@gmail.com" }
        });
        assert!(is_ls_quota_identity_aligned(&aligned, "active@gmail.com"));
        assert!(!is_ls_quota_identity_aligned(&aligned, "other@gmail.com"));
        assert_eq!(
            extract_single_aligned_ls_email(&aligned).as_deref(),
            Some("active@gmail.com")
        );

        let mixed = serde_json::json!({
            "authStatus": { "userInfo": { "email": "active@gmail.com" } },
            "localUserInfo": { "email": "stale@gmail.com" }
        });
        assert!(!is_ls_quota_identity_aligned(&mixed, "active@gmail.com"));
        assert_eq!(extract_single_aligned_ls_email(&mixed), None);

        let unauth = serde_json::json!({
            "authStatus": { "authenticated": false, "userInfo": { "email": "active@gmail.com" } }
        });
        assert!(!is_ls_quota_identity_aligned(&unauth, "active@gmail.com"));
    }

    #[test]
    fn project_capsule_account_quotas_preserves_weekly_and_5h_separately() {
        let mut pro_quota = QuotaData::new();
        pro_quota.add_model("gemini-weekly".into(), None, 72, String::new());
        pro_quota.add_model("gemini-5h".into(), None, 70, String::new());
        pro_quota.add_model("3p-weekly".into(), None, 0, String::new());
        pro_quota.add_model("3p-5h".into(), None, 40, String::new());
        assert_eq!(
            project_capsule_account_quotas(Some(&pro_quota)),
            (Some(72), Some(70), Some(0), Some(40))
        );

        let mut free_quota = QuotaData::new();
        free_quota.add_model("gemini-3.8-flash-high".into(), None, 85, String::new());
        free_quota.add_model("claude-sonnet-4-6".into(), None, 15, String::new());
        assert_eq!(
            project_capsule_account_quotas(Some(&free_quota)),
            (Some(85), None, Some(15), None)
        );

        assert_eq!(project_capsule_account_quotas(None), (None, None, None, None));
    }

    #[test]
    fn sync_model_caches_to_ls_summary_prevents_stale_model_from_overriding_view_usage() {
        let mut quota = QuotaData::new();
        quota.add_model("3p-weekly".into(), None, 80, String::new());
        quota.add_model("3p-5h".into(), None, 95, String::new());
        // 模拟昨日旧远程缓存残留的 0% 单模型
        quota.add_model(
            "claude-opus-5-5-high".into(),
            None,
            0,
            "2026-11-25T00:00:00Z".into(),
        );

        sync_model_caches_to_ls_summary(&mut quota);
        // 后续 load_account 调用 reconcile 时，绝不能把 View Usage 最新 80% 压回 0%
        crate::modules::quota::reconcile_summary_buckets_with_models(&mut quota);

        let dq = crate::modules::quota::extract_display_quotas(&quota);
        assert_eq!(dq.claude_weekly.unwrap().percentage, 80);
        assert_eq!(dq.claude_5h.unwrap().percentage, 95);
        // 且原单模型名称依然保留供权益档位判定
        assert!(quota.models.iter().any(|m| m.name == "claude-opus-5-5-high"));
    }

    #[test]
    fn inspect_conversation_resume_reason_matches_running_quota_and_skips_slash_account() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_payload BLOB);",
        )
        .unwrap();

        // 1. 正常完成对话（含历史普通工具报错 status=7）绝不误判
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (1, 132, 7, X'66696c65')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (2, 15, 3, NULL)",
            [],
        )
        .unwrap();
        assert_eq!(inspect_conversation_resume_reason(&conn), None);

        // 2. 正在运行中（status=8）→ Running
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (3, 15, 8, NULL)",
            [],
        )
        .unwrap();
        assert_eq!(
            inspect_conversation_resume_reason(&conn),
            Some(ConvResumeReason::Running)
        );

        // 3. 额度不够被暂停（step_type=17 + Individual quota reached），且后面紧跟 /acc 2 与 Hook 101 → QuotaPaused
        conn.execute("UPDATE steps SET status = 3 WHERE idx = 3", [])
            .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (4, 17, 3, ?1)",
            [b"Individual quota reached.".as_slice()],
        )
        .unwrap();
        assert_eq!(
            inspect_conversation_resume_reason(&conn),
            Some(ConvResumeReason::QuotaPaused)
        );
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (5, 14, 3, ?1)",
            [b"<USER_REQUEST>/acc 2</USER_REQUEST>".as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (6, 101, 3, ?1)",
            [b"switching".as_slice()],
        )
        .unwrap();
        assert_eq!(
            inspect_conversation_resume_reason(&conn),
            Some(ConvResumeReason::QuotaPaused)
        );
        assert!(payload_is_slash_account_command(b"/acc 2"));
        assert!(payload_is_slash_account_command(b"/account 2"));
        assert!(!payload_is_slash_account_command(b"/accept all"));

        // 4. 一旦后续正常恢复聊完（新 step_type=15, status=3）→ None
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (7, 15, 3, NULL)",
            [],
        )
        .unwrap();
        assert_eq!(inspect_conversation_resume_reason(&conn), None);

        // 5. 前台原对话在队列中时自动排到队尾
        let ordered = build_ordered_resume_queue(
            vec![
                "/c/front".to_string(),
                "/c/bg-1".to_string(),
                "/c/bg-1".to_string(),
                "/c/bg-2".to_string(),
            ],
            Some("/c/front"),
        );
        assert_eq!(ordered, vec!["/c/bg-1", "/c/bg-2", "/c/front"]);
    }
}
