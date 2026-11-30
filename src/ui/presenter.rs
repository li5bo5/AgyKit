//! 账号视图投影层（纯函数，可直接单元测试）
//!
//! 复用 `modules::quota` 中的单一事实源（`resolve_account_label_states`、`resolve_account_health_state`、
//! `extract_display_quotas` 与 `project_bucket`），保证主界面、底栏胶囊、`/account` 与 Telegram 口径严格一致。

use crate::models::{quota::ModelQuota, Account};
use crate::modules::quota::{self, AccountHealthState, BucketKind};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaSlotView {
    pub present: bool,
    pub percentage: i32,
    pub text: String,
    pub reset_text: String,
    pub depleted: bool,
}

impl Default for QuotaSlotView {
    fn default() -> Self {
        Self {
            present: false,
            percentage: -1,
            text: "--".to_string(),
            reset_text: String::new(),
            depleted: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCardView {
    pub id: String,
    pub email: String,
    pub email_prefix: String,
    pub email_domain: String,
    pub notes: String,
    pub enabled: bool,
    pub is_current: bool,
    pub is_switching: bool,
    pub is_refreshing: bool,
    pub health_label: String,
    pub health_code: String,
    pub display_label: String,
    pub label_verified: bool,
    pub label_hint: String,
    pub region_blocked: bool,
    pub auth_failed: bool,
    pub disabled: bool,
    pub disabled_reason: String,
    pub any_depleted: bool,
    pub gemini_weekly: QuotaSlotView,
    pub gemini_5h: QuotaSlotView,
    pub claude_weekly: QuotaSlotView,
    pub claude_5h: QuotaSlotView,
    pub show_error: bool,
    pub error_key: String,
    pub error_title: String,
    pub error_message: String,
    pub verify_url: String,
}

pub fn country_association_url(email: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(email.trim().as_bytes()).collect();
    format!(
        "https://policies.google.com/country-association-form?source=policies-site&pageId=none&authuser={}&Email={}",
        encoded, encoded
    )
}

/// 严格校验外链协议，仅允许 `https://` 或 `http://`，防止 `ShellExecuteW` 执行任意本地路径
pub fn is_safe_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    url::Url::parse(trimmed)
        .map(|u| matches!(u.scheme(), "https" | "http"))
        .unwrap_or(false)
}

pub fn split_email(email: &str) -> (String, String) {
    match email.find('@') {
        Some(at) if at > 0 => (email[..at].to_string(), email[at..].to_string()),
        _ => (email.to_string(), String::new()),
    }
}

pub fn is_region_blocked_account(account: &Account) -> bool {
    let Some(ref err) = account.quota_error else {
        return false;
    };
    if err.reason.as_deref() == Some("UNSUPPORTED_REGION") {
        return true;
    }
    let msg = err.message.to_ascii_lowercase();
    msg.contains("not available in your country")
        || msg.contains("location is not supported")
        || msg.contains("not eligible in your current location")
        || msg.contains("unsupported region")
}

pub fn is_auth_failed_account(account: &Account) -> bool {
    if account
        .disabled_reason
        .as_deref()
        .is_some_and(|r| r.starts_with("invalid_grant"))
    {
        return true;
    }
    let Some(ref err) = account.quota_error else {
        return false;
    };
    if err.reason.as_deref() == Some("invalid_grant") || err.code == Some(401) {
        return true;
    }
    let msg = err.message.to_ascii_lowercase();
    msg.contains("invalid_grant")
        || msg.contains("unauthenticated")
        || msg.contains("oauth error")
        || msg.contains("status 401")
}

/// 将单桶缓存按系统当前时间投影为展示槽位：
/// - 跨过预计重置时间时零网络请求自动显示 ` (已重置)` 与 `100%`（且不再标红）
/// - 未跨过重置时间时 5h 显示 ` (4h23min)`，Week `>=1d` 显示 ` (3d5h)`、`<1d` 显示 ` (15h53min)`
fn to_quota_slot(kind: BucketKind, model: Option<&ModelQuota>, now_ts: i64) -> QuotaSlotView {
    let Some(m) = model else {
        return QuotaSlotView::default();
    };
    let proj = quota::project_bucket(kind, m, now_ts);
    if proj.is_reset {
        return QuotaSlotView {
            present: true,
            percentage: 100,
            text: "已重置".to_string(),
            reset_text: " (已重置)".to_string(),
            depleted: false,
        };
    }
    QuotaSlotView {
        present: true,
        percentage: proj.percentage,
        text: format!("{}%", proj.percentage),
        reset_text: if proj.countdown_text.is_empty() {
            String::new()
        } else {
            format!(" ({})", proj.countdown_text)
        },
        depleted: proj.percentage == 0,
    }
}

fn build_label_hint(
    account: &Account,
    display_label: &str,
    actual_tier: &str,
    verified: bool,
    region_blocked: bool,
    auth_failed: bool,
) -> String {
    let unusable = account.disabled
        || account.quota.as_ref().is_some_and(|q| q.is_forbidden)
        || region_blocked
        || auth_failed
        || account
            .quota_error
            .as_ref()
            .and_then(|e| e.reason.as_deref())
            == Some("VALIDATION_REQUIRED");

    if unusable {
        "账号当前状态异常（需验证、重登或地区受限）".to_string()
    } else if account.quota.is_none() {
        if verified {
            "等待首次同步核验模型权益".to_string()
        } else {
            "额度获取失败，无法核验所选标签".to_string()
        }
    } else if verified {
        format!("权益核验一致（当前标签：{}）", display_label)
    } else {
        format!(
            "权益不符：你标记为 {}，与当前实际检测档位 {} 不一致",
            display_label, actual_tier
        )
    }
}

pub fn build_account_cards(
    accounts: &[Account],
    current_id: Option<&str>,
    switching_id: Option<&str>,
    refreshing_id: Option<&str>,
    dismissed_errors: &HashSet<String>,
) -> Vec<AccountCardView> {
    build_account_cards_at(
        accounts,
        current_id,
        switching_id,
        refreshing_id,
        dismissed_errors,
        chrono::Utc::now().timestamp(),
    )
}

pub fn build_account_cards_at(
    accounts: &[Account],
    current_id: Option<&str>,
    switching_id: Option<&str>,
    refreshing_id: Option<&str>,
    dismissed_errors: &HashSet<String>,
    now_ts: i64,
) -> Vec<AccountCardView> {
    let label_states = quota::resolve_account_label_states(accounts);

    accounts
        .iter()
        .map(|acc| {
            let is_current = current_id == Some(acc.id.as_str());
            let is_switching = switching_id == Some(acc.id.as_str());
            let is_refreshing = refreshing_id == Some(acc.id.as_str());
            let (email_prefix, email_domain) = split_email(&acc.email);

            let region_blocked = is_region_blocked_account(acc);
            let auth_failed = is_auth_failed_account(acc);

            // 与错误遮罩、标签核验保持统一异常判定口径
            let health_state = if region_blocked || auth_failed {
                AccountHealthState::Abnormal
            } else {
                quota::resolve_account_health_state(acc, is_current)
            };

            let (display_label, actual_tier, base_verified) = label_states
                .get(&acc.id)
                .map(|st| (st.display_label.clone(), st.actual_tier, st.verified))
                .unwrap_or_else(|| ("Free".to_string(), "Free", true));

            let label_verified = base_verified && !region_blocked && !auth_failed;
            let label_hint = build_label_hint(
                acc,
                &display_label,
                actual_tier,
                label_verified,
                region_blocked,
                auth_failed,
            );

            let dq = acc
                .quota
                .as_ref()
                .map(quota::extract_display_quotas)
                .unwrap_or_default();

            let gemini_weekly = to_quota_slot(BucketKind::Weekly, dq.gemini_weekly.as_ref(), now_ts);
            let gemini_5h = to_quota_slot(BucketKind::FiveHour, dq.gemini_5h.as_ref(), now_ts);
            let claude_weekly = to_quota_slot(BucketKind::Weekly, dq.claude_weekly.as_ref(), now_ts);
            let claude_5h = to_quota_slot(BucketKind::FiveHour, dq.claude_5h.as_ref(), now_ts);

            let any_depleted = gemini_weekly.depleted
                || gemini_5h.depleted
                || claude_weekly.depleted
                || claude_5h.depleted;

            let (error_key, show_error, error_title, error_message, verify_url) =
                if let Some(ref err) = acc.quota_error {
                    let key = format!("{}:{}", acc.id, err.timestamp);
                    let visible = !dismissed_errors.contains(&key);
                    let vurl = err
                        .validation_url
                        .clone()
                        .filter(|u| is_safe_http_url(u))
                        .unwrap_or_default();
                    let title = if !vurl.is_empty() {
                        "需要完成 Google 资格验证"
                    } else if auth_failed {
                        "账号登录凭证已失效"
                    } else if region_blocked {
                        "当前地区暂不支持"
                    } else {
                        "额度刷新失败"
                    };
                    (key, visible, title.to_string(), err.message.clone(), vurl)
                } else {
                    (
                        String::new(),
                        false,
                        String::new(),
                        String::new(),
                        String::new(),
                    )
                };

            AccountCardView {
                id: acc.id.clone(),
                email: acc.email.clone(),
                email_prefix,
                email_domain,
                notes: acc.notes.clone().unwrap_or_default(),
                enabled: acc.enabled || is_current,
                is_current,
                is_switching,
                is_refreshing,
                health_label: health_state.label().to_string(),
                health_code: health_state.code().to_string(),
                display_label,
                label_verified,
                label_hint,
                region_blocked,
                auth_failed,
                disabled: acc.disabled,
                disabled_reason: acc
                    .disabled_reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "已禁用".to_string()),
                any_depleted,
                gemini_weekly,
                gemini_5h,
                claude_weekly,
                claude_5h,
                show_error,
                error_key,
                error_title,
                error_message,
                verify_url,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{QuotaData, QuotaErrorInfo, TokenData};

    fn sample_account(id: &str, email: &str) -> Account {
        let token = TokenData::new(
            "a".to_string(),
            "r".to_string(),
            3600,
            Some(email.to_string()),
            None,
            None,
        );
        Account::new(id.to_string(), email.to_string(), token)
    }

    #[test]
    fn split_email_handles_normal_and_plain() {
        assert_eq!(
            split_email("alice@gmail.com"),
            ("alice".to_string(), "@gmail.com".to_string())
        );
        assert_eq!(
            split_email("plain_user"),
            ("plain_user".to_string(), String::new())
        );
    }

    #[test]
    fn safe_http_url_blocks_non_http_schemes() {
        assert!(is_safe_http_url("https://accounts.google.com/verify"));
        assert!(is_safe_http_url("http://localhost:8080/ok"));
        assert!(!is_safe_http_url("file:///C:/Windows/System32/calc.exe"));
        assert!(!is_safe_http_url(r"\\evil\share\payload.exe"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
    }

    #[test]
    fn quota_slots_project_countdown_and_local_reset_without_network() {
        let base = 1_700_000_000i64;
        let past = chrono::DateTime::from_timestamp(base - 60, 0)
            .unwrap()
            .to_rfc3339();
        let h5_future = chrono::DateTime::from_timestamp(base + 4 * 3600 + 23 * 60, 0)
            .unwrap()
            .to_rfc3339();
        let wk_under_day = chrono::DateTime::from_timestamp(base + 15 * 3600 + 53 * 60, 0)
            .unwrap()
            .to_rfc3339();
        let wk_multi_day = chrono::DateTime::from_timestamp(base + 3 * 86400 + 5 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let mut acc = sample_account("a1", "cold@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 40, wk_multi_day);
        q.add_model("gemini-5h".to_string(), None, 60, h5_future);
        q.add_model("3p-weekly".to_string(), None, 20, wk_under_day);
        q.add_model("3p-5h".to_string(), None, 0, past);
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, None, &HashSet::new(), base);
        assert_eq!(cards.len(), 1);
        let c = &cards[0];
        assert_eq!(c.health_label, "休眠中");
        assert_eq!(c.health_code, "dormant");
        assert_eq!(c.gemini_weekly.text, "40%");
        assert_eq!(c.gemini_weekly.reset_text, " (3d5h)");
        assert_eq!(c.gemini_5h.text, "60%");
        assert_eq!(c.gemini_5h.reset_text, " (4h23min)");
        assert_eq!(c.claude_weekly.text, "20%");
        assert_eq!(c.claude_weekly.reset_text, " (15h53min)");
        // 3p-5h 跨过重置时间，自动标记为已重置且不再视为 depleted
        assert_eq!(c.claude_5h.percentage, 100);
        assert_eq!(c.claude_5h.text, "已重置");
        assert_eq!(c.claude_5h.reset_text, " (已重置)");
        assert!(!c.claude_5h.depleted);
        assert!(!c.any_depleted);
    }

    #[test]
    fn label_hint_includes_actual_detected_tier_on_mismatch() {
        let mut acc = sample_account("a2", "mismatch@gmail.com");
        acc.custom_label = Some("Ultra".to_string());
        let mut q = QuotaData::new();
        q.subscription_tier = Some("FREE".to_string());
        q.add_model("gemini-weekly".to_string(), None, 100, String::new());
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], Some("a2"), None, None, &HashSet::new(), 1000);
        assert_eq!(cards[0].health_label, "活跃中");
        assert_eq!(cards[0].health_code, "active");
        assert!(!cards[0].label_verified);
        assert!(cards[0].label_hint.contains("Ultra"));
        assert!(cards[0].label_hint.contains("Free"));
    }

    #[test]
    fn build_account_cards_marks_401_and_region_errors_unverified_and_filters_unsafe_url() {
        let mut acc = sample_account("a1", "demo@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 80, String::new());
        q.add_model("3p-5h".to_string(), None, 0, String::new());
        acc.quota = Some(q);
        acc.quota_error = Some(QuotaErrorInfo {
            code: Some(401),
            message: "HTTP status 401 unauthenticated".to_string(),
            reason: None,
            validation_url: Some("file:///C:/calc.exe".to_string()),
            timestamp: 12345,
        });

        let cards = build_account_cards_at(&[acc.clone()], Some("a1"), None, None, &HashSet::new(), 1000);
        assert_eq!(cards.len(), 1);
        assert!(cards[0].is_current);
        assert_eq!(cards[0].health_label, "异常");
        assert_eq!(cards[0].health_code, "abnormal");
        assert!(cards[0].any_depleted);
        assert!(cards[0].auth_failed);
        assert!(!cards[0].label_verified);
        assert!(cards[0].label_hint.contains("异常"));
        assert!(cards[0].verify_url.is_empty());
        assert_eq!(cards[0].error_title, "账号登录凭证已失效");

        let mut dismissed = HashSet::new();
        dismissed.insert("a1:12345".to_string());
        let cards2 = build_account_cards_at(&[acc], Some("a1"), None, None, &dismissed, 1000);
        assert!(!cards2[0].show_error);
    }
}
