//! 账号视图投影层（纯函数，可直接单元测试）
//!
//! 复用 `modules::quota` 中的单一事实源（`resolve_account_label_states`、`resolve_account_health_state`、
//! `extract_display_quotas` 与 `project_bucket`），保证主界面、顶栏悬浮窗、`/acc` 与 Telegram 口径严格一致。

use crate::models::{quota::ModelQuota, Account};
use crate::modules::quota::{self, BucketKind};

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
    pub enabled: bool,
    pub is_current: bool,
    pub is_switching: bool,
    pub health_label: String,
    pub health_code: String,
    pub display_label: String,
    pub label_verified: bool,
    pub label_hint: String,
    pub any_depleted: bool,
    pub gemini_weekly: QuotaSlotView,
    pub gemini_5h: QuotaSlotView,
    pub claude_weekly: QuotaSlotView,
    pub claude_5h: QuotaSlotView,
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

/// 将周额度缓存按系统当前时间投影为展示槽位，并同步返回原始投影供同组 5h 联动压制复用
fn to_weekly_slot(
    model: Option<&ModelQuota>,
    now_ts: i64,
) -> (QuotaSlotView, Option<quota::BucketProjection>) {
    let Some(m) = model else {
        return (QuotaSlotView::default(), None);
    };
    let proj = quota::project_bucket(BucketKind::Weekly, m, now_ts);
    let slot = if proj.is_reset {
        QuotaSlotView {
            present: true,
            percentage: 100,
            text: "已重置".to_string(),
            reset_text: " (已重置)".to_string(),
            depleted: false,
        }
    } else {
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
    };
    (slot, Some(proj))
}

/// 将 5h 额度投影为展示槽位：
/// 当同组周额度归 0（且未跨过重置时间）时，5h 保留原有左文案（含“已重置”或倒计时），右文案强制显示普通灰字 `0%`，
/// 圆环进度 `0` 且 `depleted: false`（渲染为灰色空圆圈，仅周额度行标红）。
fn to_five_hour_slot(
    model: Option<&ModelQuota>,
    weekly_proj: Option<&quota::BucketProjection>,
    now_ts: i64,
) -> QuotaSlotView {
    let Some(m) = model else {
        return QuotaSlotView::default();
    };
    let (proj, capped_by_weekly) = quota::project_five_hour_with_weekly_cap(m, weekly_proj, now_ts);
    if capped_by_weekly {
        return QuotaSlotView {
            present: true,
            percentage: 0,
            text: "0%".to_string(),
            reset_text: if proj.countdown_text.is_empty() {
                String::new()
            } else {
                format!(" ({})", proj.countdown_text)
            },
            depleted: false,
        };
    }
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
) -> String {
    if account.quota.is_none() {
        "等待首次同步核验模型权益".to_string()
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
) -> Vec<AccountCardView> {
    build_account_cards_at(
        accounts,
        current_id,
        switching_id,
        chrono::Utc::now().timestamp(),
    )
}

pub fn build_account_cards_at(
    accounts: &[Account],
    current_id: Option<&str>,
    switching_id: Option<&str>,
    now_ts: i64,
) -> Vec<AccountCardView> {
    let label_states = quota::resolve_account_label_states(accounts);

    accounts
        .iter()
        .map(|acc| {
            let is_current = current_id == Some(acc.id.as_str());
            let is_switching = switching_id == Some(acc.id.as_str());
            let (email_prefix, email_domain) = split_email(&acc.email);
            let health_state = quota::resolve_account_health_state(acc, is_current);

            let (display_label, actual_tier, label_verified) = label_states
                .get(&acc.id)
                .map(|st| (st.display_label.clone(), st.actual_tier, st.verified))
                .unwrap_or_else(|| ("Free".to_string(), "Free", true));

            let label_hint = build_label_hint(acc, &display_label, actual_tier, label_verified);

            let dq = acc
                .quota
                .as_ref()
                .map(quota::extract_display_quotas)
                .unwrap_or_default();

            let (gemini_weekly, gemini_wk_proj) =
                to_weekly_slot(dq.gemini_weekly.as_ref(), now_ts);
            let gemini_5h =
                to_five_hour_slot(dq.gemini_5h.as_ref(), gemini_wk_proj.as_ref(), now_ts);
            let (claude_weekly, claude_wk_proj) =
                to_weekly_slot(dq.claude_weekly.as_ref(), now_ts);
            let claude_5h =
                to_five_hour_slot(dq.claude_5h.as_ref(), claude_wk_proj.as_ref(), now_ts);

            let any_depleted = gemini_weekly.depleted
                || gemini_5h.depleted
                || claude_weekly.depleted
                || claude_5h.depleted;

            AccountCardView {
                id: acc.id.clone(),
                email: acc.email.clone(),
                email_prefix,
                email_domain,
                enabled: acc.enabled || is_current,
                is_current,
                is_switching,
                health_label: health_state.label().to_string(),
                health_code: health_state.code().to_string(),
                display_label,
                label_verified,
                label_hint,
                any_depleted,
                gemini_weekly,
                gemini_5h,
                claude_weekly,
                claude_5h,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{QuotaData, TokenData};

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

        let cards = build_account_cards_at(&[acc], None, None, base);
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
        assert_eq!(c.claude_5h.percentage, 100);
        assert_eq!(c.claude_5h.text, "已重置");
        assert_eq!(c.claude_5h.reset_text, " (已重置)");
        assert!(!c.claude_5h.depleted);
        assert!(!c.any_depleted);
    }

    #[test]
    fn label_hint_and_disabled_state_reflect_local_truth() {
        let mut acc = sample_account("a2", "mismatch@gmail.com");
        acc.custom_label = Some("Ultra".to_string());
        let mut q = QuotaData::new();
        q.subscription_tier = Some("FREE".to_string());
        q.add_model("gemini-weekly".to_string(), None, 100, String::new());
        acc.quota = Some(q);

        let mut paused = sample_account("a3", "paused@gmail.com");
        paused.enabled = false;

        let cards = build_account_cards_at(&[acc, paused], Some("a2"), None, 1000);
        assert_eq!(cards[0].health_label, "活跃中");
        assert_eq!(cards[0].health_code, "active");
        assert!(!cards[0].label_verified);
        assert!(cards[0].label_hint.contains("Ultra"));
        assert!(cards[0].label_hint.contains("Free"));

        assert_eq!(cards[1].health_label, "已停用");
        assert_eq!(cards[1].health_code, "disabled");
        assert!(!cards[1].enabled);
    }

    #[test]
    fn weekly_zero_forces_five_hour_to_zero_percent_with_grey_empty_ring() {
        let base = 1_700_000_000i64;
        let past = chrono::DateTime::from_timestamp(base - 60, 0)
            .unwrap()
            .to_rfc3339();
        let wk_future = chrono::DateTime::from_timestamp(base + 5 * 86400 + 18 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let mut acc = sample_account("a4", "capped@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 0, wk_future.clone());
        q.add_model("gemini-5h".to_string(), None, 100, past);
        q.add_model("3p-weekly".to_string(), None, 0, wk_future);
        q.add_model("3p-5h".to_string(), None, 88, String::new());
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, base);
        let c = &cards[0];
        // 周额度行标红；同组 5h 行保持 0% + 灰色空圆圈（depleted = false）
        assert!(c.gemini_weekly.depleted);
        assert_eq!(c.gemini_5h.percentage, 0);
        assert_eq!(c.gemini_5h.text, "0%");
        assert_eq!(c.gemini_5h.reset_text, " (已重置)");
        assert!(!c.gemini_5h.depleted);

        assert!(c.claude_weekly.depleted);
        assert_eq!(c.claude_5h.percentage, 0);
        assert_eq!(c.claude_5h.text, "0%");
        assert_eq!(c.claude_5h.reset_text, "");
        assert!(!c.claude_5h.depleted);
        assert!(c.any_depleted);
    }
}
