use crate::models::QuotaData;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountHealthState {
    Active,
    Dormant,
    Disabled,
}

impl AccountHealthState {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Active => "活跃中",
            Self::Dormant => "休眠中",
            Self::Disabled => "已停用",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BucketKind {
    FiveHour,
    Weekly,
}

/// 视图层投影出的额度桶展示态，仅用于展示而不回写磁盘原始配额
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BucketProjection {
    pub percentage: i32,
    pub is_reset: bool,
    pub countdown_text: String,
    pub inline_summary: String,
}

pub(crate) fn resolve_account_health_state(
    account: &crate::models::Account,
    is_current: bool,
) -> AccountHealthState {
    if is_current {
        AccountHealthState::Active
    } else if !account.enabled {
        AccountHealthState::Disabled
    } else {
        AccountHealthState::Dormant
    }
}

/// 零堆分配计算额度桶当前有效百分比、是否已过 reset_time 重置，以及未到期剩余秒数
pub(crate) fn project_bucket_state(
    slot: &crate::models::quota::ModelQuota,
    now_ts: i64,
) -> (i32, bool, Option<i64>) {
    let trimmed_rt = slot.reset_time.trim();
    if !trimmed_rt.is_empty() {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed_rt) {
            let ts = dt.timestamp();
            if now_ts >= ts {
                return (100, true, None);
            }
            return (slot.percentage.clamp(0, 100), false, Some(ts - now_ts));
        }
    }
    (slot.percentage.clamp(0, 100), false, None)
}

/// 越过 reset_time 后自动投影为 100%「已重置」，不修改原始持久化数据
pub(crate) fn project_bucket(
    kind: BucketKind,
    slot: &crate::models::quota::ModelQuota,
    now_ts: i64,
) -> BucketProjection {
    let prefix = match kind {
        BucketKind::FiveHour => "5h",
        BucketKind::Weekly => "Week",
    };
    let (pct, is_reset, remain_opt) = project_bucket_state(slot, now_ts);
    if is_reset {
        return BucketProjection {
            percentage: 100,
            is_reset: true,
            countdown_text: "已重置".to_string(),
            inline_summary: format!("{} 已重置", prefix),
        };
    }
    if let Some(remain) = remain_opt {
        let countdown_text = format_duration_for_bucket(kind, remain);
        return BucketProjection {
            percentage: pct,
            is_reset: false,
            inline_summary: format!("{} {}% ({})", prefix, pct, countdown_text),
            countdown_text,
        };
    }

    BucketProjection {
        percentage: pct,
        is_reset: false,
        countdown_text: String::new(),
        inline_summary: format!("{} {}%", prefix, pct),
    }
}

/// 同组周额度耗尽（<=0）或处于「已重置」休眠态时，5h 限额不生效/待切号同步，统一隐藏
pub(crate) fn should_display_five_hour_bucket(weekly_proj: Option<&BucketProjection>) -> bool {
    !weekly_proj.is_some_and(|w| w.is_reset || w.percentage <= 0)
}

pub(crate) fn format_duration_for_bucket(kind: BucketKind, remain_secs: i64) -> String {
    let secs = remain_secs.max(0);
    match kind {
        BucketKind::Weekly if secs >= 86_400 => {
            let days = secs / 86_400;
            let hours = (secs % 86_400) / 3600;
            format!("{}d{}h", days, hours)
        }
        BucketKind::FiveHour | BucketKind::Weekly => {
            let hours = secs / 3600;
            let mins = (secs % 3600) / 60;
            if hours > 0 {
                format!("{}h{}min", hours, mins)
            } else {
                format!("{}min", mins.max(1))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExhaustedQuotaTarget {
    Gemini,
    Claude,
    Both,
}

impl ExhaustedQuotaTarget {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini",
            Self::Claude => "Claude",
            Self::Both => "Gemini+Claude",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AutoRotateSelection {
    pub account_id: String,
    pub account_email: String,
    pub reason: String,
}

pub(crate) fn detect_exhausted_target_for_mode(
    quota: &QuotaData,
    mode: &str,
    now_ts: i64,
) -> Option<ExhaustedQuotaTarget> {
    let trimmed = mode.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
        return None;
    }
    let d = extract_display_quotas(quota);
    let slot_zero = |slot: Option<&crate::models::quota::ModelQuota>| -> bool {
        slot.is_some_and(|s| {
            let (pct, is_reset, _) = project_bucket_state(s, now_ts);
            !is_reset && pct <= 0
        })
    };

    let gemini_zero = slot_zero(d.gemini_5h.as_ref()) || slot_zero(d.gemini_weekly.as_ref());
    let claude_zero = slot_zero(d.claude_5h.as_ref()) || slot_zero(d.claude_weekly.as_ref());
    if trimmed.eq_ignore_ascii_case("gemini") {
        gemini_zero.then_some(ExhaustedQuotaTarget::Gemini)
    } else if trimmed.eq_ignore_ascii_case("claude") {
        claude_zero.then_some(ExhaustedQuotaTarget::Claude)
    } else if trimmed.eq_ignore_ascii_case("both") {
        let has_gemini = d.gemini_5h.is_some() || d.gemini_weekly.is_some();
        let has_claude = d.claude_5h.is_some() || d.claude_weekly.is_some();
        let all_present_exhausted = (has_gemini || has_claude)
            && (!has_gemini || gemini_zero)
            && (!has_claude || claude_zero);
        if !all_present_exhausted {
            None
        } else {
            match (has_gemini, has_claude) {
                (true, true) => Some(ExhaustedQuotaTarget::Both),
                (true, false) => Some(ExhaustedQuotaTarget::Gemini),
                (false, true) => Some(ExhaustedQuotaTarget::Claude),
                (false, false) => None,
            }
        }
    } else {
        None
    }
}

fn group_has_real_available_quota(
    h5: Option<&crate::models::quota::ModelQuota>,
    wk: Option<&crate::models::quota::ModelQuota>,
    now_ts: i64,
) -> bool {
    if h5.is_none() && wk.is_none() {
        return false;
    }
    let h5_ok = h5.is_none_or(|s| project_bucket_state(s, now_ts).0 > 0);
    let wk_ok = wk.is_none_or(|s| project_bucket_state(s, now_ts).0 > 0);
    h5_ok && wk_ok
}

/// 仅从已启用账号中严格按卡片顺位（从左到右、从上到下）自当前账号向后环形查找；
/// 双组监控优先取环形首个双组均可用账号，无双组可用时按同一环形顺位回退首个单组可用账号。
pub(crate) fn select_best_auto_rotate_candidate(
    accounts: &[crate::models::Account],
    current_id: &str,
    target: ExhaustedQuotaTarget,
    now_ts: i64,
) -> Option<AutoRotateSelection> {
    let len = accounts.len();
    if len == 0 {
        return None;
    }

    let start_idx = accounts
        .iter()
        .position(|acc| acc.id == current_id)
        .map(|idx| (idx + 1) % len)
        .unwrap_or(0);

    let mut fallback_single: Option<AutoRotateSelection> = None;

    for offset in 0..len {
        let card_idx = (start_idx + offset) % len;
        let acc = &accounts[card_idx];
        if acc.id == current_id || !acc.enabled {
            continue;
        }
        let Some(ref quota) = acc.quota else {
            continue;
        };

        let d = extract_display_quotas(quota);
        let g_avail =
            group_has_real_available_quota(d.gemini_5h.as_ref(), d.gemini_weekly.as_ref(), now_ts);
        let c_avail =
            group_has_real_available_quota(d.claude_5h.as_ref(), d.claude_weekly.as_ref(), now_ts);

        match target {
            ExhaustedQuotaTarget::Gemini if g_avail => {
                return Some(AutoRotateSelection {
                    account_id: acc.id.clone(),
                    account_email: acc.email.clone(),
                    reason: format!("Gemini 可用 · 卡片顺位 #{}", card_idx + 1),
                });
            }
            ExhaustedQuotaTarget::Claude if c_avail => {
                return Some(AutoRotateSelection {
                    account_id: acc.id.clone(),
                    account_email: acc.email.clone(),
                    reason: format!("Claude 可用 · 卡片顺位 #{}", card_idx + 1),
                });
            }
            ExhaustedQuotaTarget::Both => {
                if g_avail && c_avail {
                    return Some(AutoRotateSelection {
                        account_id: acc.id.clone(),
                        account_email: acc.email.clone(),
                        reason: format!("Gemini+Claude 可用 · 卡片顺位 #{}", card_idx + 1),
                    });
                }
                if fallback_single.is_none() && (g_avail || c_avail) {
                    let matched_desc = if g_avail { "Gemini" } else { "Claude" };
                    fallback_single = Some(AutoRotateSelection {
                        account_id: acc.id.clone(),
                        account_email: acc.email.clone(),
                        reason: format!("{} 可用 · 卡片顺位 #{}", matched_desc, card_idx + 1),
                    });
                }
            }
            _ => {}
        }
    }

    fallback_single
}

pub(crate) fn fraction_to_percentage(fraction: f64) -> i32 {
    ((fraction.clamp(0.0, 1.0) * 100.0) + 1e-6).floor() as i32
}

pub(crate) fn is_summary_bucket(name: &str) -> bool {
    let trimmed = name.trim();
    [
        "3p-5h",
        "claude:5h",
        "3p-weekly",
        "claude:weekly",
        "gemini-5h",
        "gemini:5h",
        "gemini-weekly",
        "gemini:weekly",
    ]
    .iter()
    .any(|target| trimmed.eq_ignore_ascii_case(target))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DisplayQuotas {
    pub gemini_weekly: Option<crate::models::quota::ModelQuota>,
    pub gemini_5h: Option<crate::models::quota::ModelQuota>,
    pub claude_weekly: Option<crate::models::quota::ModelQuota>,
    pub claude_5h: Option<crate::models::quota::ModelQuota>,
}

pub(crate) fn extract_display_quotas(quota: &QuotaData) -> DisplayQuotas {
    let find_exact = |names: &[&str]| -> Option<crate::models::quota::ModelQuota> {
        quota
            .models
            .iter()
            .find(|m| {
                let trimmed = m.name.trim();
                names.iter().any(|target| trimmed.eq_ignore_ascii_case(target))
            })
            .cloned()
    };

    DisplayQuotas {
        gemini_weekly: find_exact(&["gemini-weekly", "gemini:weekly"]),
        gemini_5h: find_exact(&["gemini-5h", "gemini:5h"]),
        claude_weekly: find_exact(&["3p-weekly", "claude:weekly"]),
        claude_5h: find_exact(&["3p-5h", "claude:5h"]),
    }
}

pub(crate) fn is_pro_quota(quota: &QuotaData) -> bool {
    let raw_tier = quota
        .subscription_tier
        .as_deref()
        .or(quota.tier_id.as_deref())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if raw_tier.contains("free")
        || raw_tier.contains("starter")
        || raw_tier.contains("unspecified")
    {
        return false;
    }
    let has_paid_bucket = quota.models.iter().any(|m| {
        let trimmed = m.name.trim();
        [
            "gemini-5h",
            "gemini:5h",
            "3p-5h",
            "claude:5h",
            "3p-weekly",
            "claude:weekly",
        ]
        .iter()
        .any(|target| trimmed.eq_ignore_ascii_case(target))
    });
    raw_tier.contains("pro")
        || raw_tier.contains("ultra")
        || raw_tier.contains("g1")
        || raw_tier.contains("standard")
        || raw_tier.contains("paid")
        || has_paid_bucket
}

#[derive(Debug, Clone)]
pub(crate) struct AccountLabelState {
    pub display_label: String,
    pub verified: bool,
}

pub(crate) fn normalize_custom_label(raw: Option<&str>) -> Option<&'static str> {
    let s = raw.map(str::trim).unwrap_or("");
    if s.eq_ignore_ascii_case("ultra") {
        Some("Ultra")
    } else if s.eq_ignore_ascii_case("pro") {
        Some("Pro")
    } else if s.eq_ignore_ascii_case("pixel") {
        Some("Pixel")
    } else if s.eq_ignore_ascii_case("edu") {
        Some("Edu")
    } else if s.eq_ignore_ascii_case("free") {
        Some("Free")
    } else {
        None
    }
}

pub(crate) fn is_ultra_quota(quota: &QuotaData) -> bool {
    let lower = quota
        .subscription_tier
        .as_deref()
        .or(quota.tier_id.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    lower.contains("ultra") || lower.contains("pro_ultimate")
}

pub(crate) fn has_claude_model_capability(quota: &QuotaData) -> bool {
    quota.models.iter().any(|m| {
        let trimmed = m.name.trim();
        ["3p-weekly", "claude:weekly", "3p-5h", "claude:5h"]
            .iter()
            .any(|target| trimmed.eq_ignore_ascii_case(target))
    })
}

fn resolve_single_account_actual_tier(quota: &QuotaData) -> &'static str {
    if is_ultra_quota(quota) {
        "Ultra"
    } else if !is_pro_quota(quota) {
        "Free"
    } else if quota.has_paid_pro_lock == Some(true) || !has_claude_model_capability(quota) {
        "Edu"
    } else {
        "Pro"
    }
}

pub(crate) fn resolve_account_label_states(
    accounts: &[crate::models::Account],
) -> std::collections::HashMap<String, AccountLabelState> {
    let mut out = std::collections::HashMap::with_capacity(accounts.len());
    for acc in accounts {
        let actual_kind = acc
            .quota
            .as_ref()
            .map(resolve_single_account_actual_tier)
            .unwrap_or("Free");
        let default_label = if actual_kind == "Pro" {
            "Pixel"
        } else {
            actual_kind
        };
        let selected = normalize_custom_label(acc.custom_label.as_deref()).unwrap_or(default_label);

        let verified = if acc.quota.is_none() {
            true
        } else {
            match selected {
                "Ultra" => actual_kind == "Ultra",
                "Pro" | "Pixel" => actual_kind == "Pro",
                "Edu" => actual_kind == "Edu",
                "Free" => actual_kind == "Free",
                _ => false,
            }
        };

        out.insert(
            acc.id.clone(),
            AccountLabelState {
                display_label: selected.to_string(),
                verified,
            },
        );
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TokenData;

    #[test]
    fn test_bucket_projection_countdown_and_auto_reset() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .timestamp();

        let slot_5h = crate::models::quota::ModelQuota {
            name: "gemini-5h".to_string(),
            display_name: None,
            percentage: 80,
            reset_time: "2026-11-30T14:23:00Z".to_string(),
        };
        let p5 = project_bucket(BucketKind::FiveHour, &slot_5h, now);
        assert!(!p5.is_reset);
        assert_eq!(p5.countdown_text, "4h23min");
        assert_eq!(p5.inline_summary, "5h 80% (4h23min)");

        let after = chrono::DateTime::parse_from_rfc3339("2026-11-30T14:25:00Z")
            .unwrap()
            .timestamp();
        let p5_reset = project_bucket(BucketKind::FiveHour, &slot_5h, after);
        assert!(p5_reset.is_reset);
        assert_eq!(p5_reset.percentage, 100);
        assert_eq!(p5_reset.countdown_text, "已重置");
        assert_eq!(p5_reset.inline_summary, "5h 已重置");

        let slot_week_long = crate::models::quota::ModelQuota {
            name: "gemini-weekly".to_string(),
            display_name: None,
            percentage: 60,
            reset_time: "2026-12-03T15:00:00Z".to_string(),
        };
        let pwl = project_bucket(BucketKind::Weekly, &slot_week_long, now);
        assert_eq!(pwl.countdown_text, "3d5h");
        assert_eq!(pwl.inline_summary, "Week 60% (3d5h)");
    }

    #[test]
    fn test_health_state_three_enums() {
        let token = TokenData::new(
            "a".into(),
            "r".into(),
            3600,
            Some("u@test.com".into()),
            None,
        );
        let mut acc = crate::models::Account::new("id1".into(), "u@test.com".into(), token);
        assert_eq!(
            resolve_account_health_state(&acc, true),
            AccountHealthState::Active
        );
        assert_eq!(
            resolve_account_health_state(&acc, false),
            AccountHealthState::Dormant
        );
        acc.enabled = false;
        assert_eq!(
            resolve_account_health_state(&acc, false),
            AccountHealthState::Disabled
        );
        assert_eq!(
            resolve_account_health_state(&acc, true),
            AccountHealthState::Active
        );
    }

    #[test]
    fn test_auto_rotate_judges_by_enabled_state_and_available_group_not_tier_label() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .timestamp();

        let make_acc = |id: &str,
                        tier: &str,
                        paid_pro_lock: Option<bool>,
                        custom_label: Option<&str>,
                        g5: Option<(i32, &str)>,
                        gw: Option<(i32, &str)>,
                        c5: Option<(i32, &str)>,
                        cw: Option<(i32, &str)>| {
            let email = format!("{}@test.com", id);
            let token =
                TokenData::new("a".into(), "r".into(), 3600, Some(email.clone()), None);
            let mut acc = crate::models::Account::new(id.into(), email, token);
            acc.custom_label = custom_label.map(str::to_string);
            let mut q = QuotaData::new();
            q.subscription_tier = Some(tier.into());
            q.has_paid_pro_lock = paid_pro_lock;
            if let Some((pct, rt)) = g5 {
                q.add_model("gemini-5h".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = gw {
                q.add_model("gemini-weekly".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = c5 {
                q.add_model("3p-5h".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = cw {
                q.add_model("3p-weekly".into(), None, pct, rt.into());
            }
            acc.quota = Some(q);
            acc
        };

        let cur = make_acc(
            "cur",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((0, "2026-11-30T14:00:00Z")),
            Some((30, "2026-12-03T10:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        assert_eq!(
            detect_exhausted_target_for_mode(cur.quota.as_ref().unwrap(), "both", now),
            None
        );
        assert_eq!(
            detect_exhausted_target_for_mode(cur.quota.as_ref().unwrap(), "gemini", now),
            Some(ExhaustedQuotaTarget::Gemini)
        );
        let pro_both_zero = make_acc(
            "pro_both_zero",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((0, "2026-11-30T14:00:00Z")),
            Some((30, "2026-12-03T10:00:00Z")),
            Some((0, "2026-11-30T14:00:00Z")),
            Some((50, "2026-12-03T10:00:00Z")),
        );
        assert_eq!(
            detect_exhausted_target_for_mode(pro_both_zero.quota.as_ref().unwrap(), "both", now),
            Some(ExhaustedQuotaTarget::Both)
        );
        let edu_zero = make_acc(
            "edu_zero",
            "PRO",
            Some(true),
            Some("Edu"),
            Some((0, "2026-11-30T14:00:00Z")),
            Some((30, "2026-12-03T10:00:00Z")),
            None,
            None,
        );
        assert_eq!(
            detect_exhausted_target_for_mode(edu_zero.quota.as_ref().unwrap(), "both", now),
            Some(ExhaustedQuotaTarget::Gemini)
        );
        let edu_enabled_sooner = make_acc(
            "edu_soon",
            "PRO",
            Some(true),
            Some("Edu"),
            Some((100, "2026-11-30T12:00:00Z")),
            Some((80, "2026-11-30T11:00:00Z")),
            None,
            None,
        );
        let pro_later_wk = make_acc(
            "pro_later_wk",
            "PRO",
            Some(false),
            Some("Pixel"),
            Some((80, "2026-11-30T14:00:00Z")),
            Some((25, "2026-12-01T10:00:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        let mut pro_paused = make_acc(
            "pro_paused",
            "PRO",
            Some(false),
            Some("Pro"),
            Some((100, "2026-11-30T10:30:00Z")),
            Some((90, "2026-11-30T10:15:00Z")),
            Some((100, "")),
            Some((100, "")),
        );
        pro_paused.enabled = false;

        let picked_gemini = select_best_auto_rotate_candidate(
            &[
                cur.clone(),
                edu_enabled_sooner.clone(),
                pro_paused.clone(),
                pro_later_wk.clone(),
            ],
            "cur",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should pick enabled edu_soon for Gemini");
        assert_eq!(picked_gemini.account_id, "edu_soon");

        let picked_claude = select_best_auto_rotate_candidate(
            &[
                cur,
                edu_enabled_sooner.clone(),
                pro_paused.clone(),
                pro_later_wk.clone(),
            ],
            "cur",
            ExhaustedQuotaTarget::Claude,
            now,
        )
        .expect("should pick pro_later_wk for Claude");
        assert_eq!(picked_claude.account_id, "pro_later_wk");

        let picked_both_from_edu = select_best_auto_rotate_candidate(
            &[edu_zero, edu_enabled_sooner, pro_paused, pro_later_wk],
            "edu_zero",
            ExhaustedQuotaTarget::Both,
            now,
        )
        .expect("should prioritize dual-group pro_later_wk for Both");
        assert_eq!(picked_both_from_edu.account_id, "pro_later_wk");
        assert!(picked_both_from_edu.reason.contains("卡片顺位 #4"));
    }

    #[test]
    fn test_auto_rotate_follows_card_order_circularly_from_current_without_weekly_urgency_override()
    {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00Z")
            .unwrap()
            .timestamp();

        let make = |id: &str,
                    enabled: bool,
                    g5: Option<(i32, &str)>,
                    gw: Option<(i32, &str)>,
                    c5: Option<(i32, &str)>,
                    cw: Option<(i32, &str)>| {
            let email = format!("{}@test.com", id);
            let token =
                TokenData::new("a".into(), "r".into(), 3600, Some(email.clone()), None);
            let mut acc = crate::models::Account::new(id.into(), email, token);
            acc.enabled = enabled;
            let mut q = QuotaData::new();
            if let Some((pct, rt)) = g5 {
                q.add_model("gemini-5h".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = gw {
                q.add_model("gemini-weekly".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = c5 {
                q.add_model("3p-5h".into(), None, pct, rt.into());
            }
            if let Some((pct, rt)) = cw {
                q.add_model("3p-weekly".into(), None, pct, rt.into());
            }
            acc.quota = Some(q);
            acc
        };

        // #1 与 #4 周重置极迫近（15分钟后），#3 满额无倒计时；当前在 #2 时必须严格向后选 #3
        let a1_urgent = make(
            "a1",
            true,
            Some((100, "")),
            Some((40, "2026-11-30T10:15:00Z")),
            Some((100, "")),
            Some((40, "2026-11-30T10:15:00Z")),
        );
        let a2_cur = make(
            "a2",
            true,
            Some((0, "2026-11-30T14:00:00Z")),
            Some((20, "2026-12-03T10:00:00Z")),
            Some((0, "2026-11-30T14:00:00Z")),
            Some((20, "2026-12-03T10:00:00Z")),
        );
        let a3_full = make(
            "a3",
            true,
            Some((100, "")),
            Some((100, "")),
            Some((100, "")),
            Some((100, "")),
        );
        let a4_urgent = make(
            "a4",
            true,
            Some((100, "")),
            Some((30, "2026-11-30T10:15:00Z")),
            Some((100, "")),
            Some((30, "2026-11-30T10:15:00Z")),
        );

        let list = [
            a1_urgent.clone(),
            a2_cur.clone(),
            a3_full.clone(),
            a4_urgent.clone(),
        ];

        // 1. 当前在 #2 -> 向后优先选 #3，不被 #1/#4 的迫近周重置插队
        let next_from_a2 = select_best_auto_rotate_candidate(
            &list,
            "a2",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should pick #3 after #2");
        assert_eq!(next_from_a2.account_id, "a3");
        assert!(next_from_a2.reason.contains("卡片顺位 #3"));

        // 2. 当前在末尾 #4 -> 环形绕回 #1
        let wrap_from_a4 = select_best_auto_rotate_candidate(
            &list,
            "a4",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should wrap to #1 after #4");
        assert_eq!(wrap_from_a4.account_id, "a1");
        assert!(wrap_from_a4.reason.contains("卡片顺位 #1"));

        // 3. 当前在 #2，#3 停用、#4 耗尽 -> 跳过后绕回 #1
        let a3_disabled = make("a3", false, Some((100, "")), Some((100, "")), None, None);
        let a4_zero = make(
            "a4",
            true,
            Some((0, "2026-11-30T14:00:00Z")),
            Some((10, "2026-12-03T10:00:00Z")),
            None,
            None,
        );
        let wrap_skip = select_best_auto_rotate_candidate(
            &[a1_urgent.clone(), a2_cur.clone(), a3_disabled, a4_zero],
            "a2",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should skip disabled/exhausted and wrap to #1");
        assert_eq!(wrap_skip.account_id, "a1");
        assert!(wrap_skip.reason.contains("卡片顺位 #1"));

        // 4. Both 模式：双组齐全优先（即使顺位更近的 #3 仅单组可用，也优先选环形靠前的双组号 #4）
        let a1_single = make("a1", true, Some((100, "")), Some((100, "")), None, None);
        let a3_single = make("a3", true, Some((100, "")), Some((100, "")), None, None);
        let both_prefer_dual = select_best_auto_rotate_candidate(
            &[a1_single.clone(), a2_cur.clone(), a3_single.clone(), a4_urgent],
            "a2",
            ExhaustedQuotaTarget::Both,
            now,
        )
        .expect("should prefer dual-group #4 over single-group #3");
        assert_eq!(both_prefer_dual.account_id, "a4");
        assert!(both_prefer_dual.reason.contains("卡片顺位 #4"));

        // 5. Both 模式：全无双组可用时，按同一环形向后顺位回退选首个单组可用号 #3（而非 #1）
        let both_fallback_single = select_best_auto_rotate_candidate(
            &[a1_single, a2_cur, a3_single],
            "a2",
            ExhaustedQuotaTarget::Both,
            now,
        )
        .expect("should fall back to first single-group candidate after current (#3)");
        assert_eq!(both_fallback_single.account_id, "a3");
        assert!(both_fallback_single.reason.contains("卡片顺位 #3"));
    }

    #[test]
    fn test_label_verification_judges_each_account_independently_by_models() {
        let make = |id: &str,
                    tier: &str,
                    lock: Option<bool>,
                    label: Option<&str>,
                    has_5h: bool,
                    has_claude: bool| {
            let email = format!("{}@gmail.com", id);
            let token =
                TokenData::new("a".into(), "r".into(), 3600, Some(email.clone()), None);
            let mut acc = crate::models::Account::new(id.into(), email, token);
            acc.custom_label = label.map(str::to_string);
            let mut q = QuotaData::new();
            q.subscription_tier = Some(tier.into());
            q.has_paid_pro_lock = lock;
            q.add_model("gemini-weekly".into(), None, 100, String::new());
            if has_5h {
                q.add_model("gemini-5h".into(), None, 80, String::new());
            }
            if has_claude {
                q.add_model("3p-weekly".into(), None, 100, String::new());
                q.add_model("3p-5h".into(), None, 100, String::new());
            }
            acc.quota = Some(q);
            acc
        };

        let p1 = make("p1", "g1-pro-tier", Some(false), Some("Pro"), true, true);
        let p2 = make("p2", "g1-pro-tier", Some(false), Some("Pixel"), true, true);
        let unlocked_labeled_edu = make("p3", "g1-pro-tier", Some(false), Some("Edu"), true, true);
        let locked_edu = make("e1", "g1-pro-tier", Some(true), Some("Edu"), true, false);
        let free_ok = make("f1", "free-tier", Some(true), Some("Free"), false, false);
        let ultra_ok = make(
            "u1",
            "TEAMS_TIER_PRO_ULTIMATE",
            Some(false),
            Some("Ultra"),
            true,
            true,
        );

        let states_no_edu = resolve_account_label_states(&[
            p1.clone(),
            p2.clone(),
            unlocked_labeled_edu.clone(),
            free_ok.clone(),
        ]);
        assert!(states_no_edu["p1"].verified);
        assert_eq!(
            resolve_single_account_actual_tier(p1.quota.as_ref().unwrap()),
            "Pro"
        );
        assert!(states_no_edu["p2"].verified);
        assert_eq!(
            resolve_single_account_actual_tier(p2.quota.as_ref().unwrap()),
            "Pro"
        );
        assert!(!states_no_edu["p3"].verified);
        assert_eq!(
            resolve_single_account_actual_tier(unlocked_labeled_edu.quota.as_ref().unwrap()),
            "Pro"
        );
        assert!(states_no_edu["f1"].verified);
        assert_eq!(
            resolve_single_account_actual_tier(free_ok.quota.as_ref().unwrap()),
            "Free"
        );

        let states_with_edu =
            resolve_account_label_states(&[p1, locked_edu.clone(), ultra_ok.clone()]);
        assert!(states_with_edu["e1"].verified);
        assert_eq!(
            resolve_single_account_actual_tier(locked_edu.quota.as_ref().unwrap()),
            "Edu"
        );
        assert!(states_with_edu["u1"].verified);
        assert_eq!(
            resolve_single_account_actual_tier(ultra_ok.quota.as_ref().unwrap()),
            "Ultra"
        );
    }

    #[test]
    fn should_display_five_hour_bucket_hides_on_weekly_zero_and_weekly_reset() {
        let base = 1_700_000_000i64;
        let past = chrono::DateTime::from_timestamp(base - 60, 0)
            .unwrap()
            .to_rfc3339();
        let wk_future = chrono::DateTime::from_timestamp(base + 5 * 86400 + 6 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let wk_zero = project_bucket(
            BucketKind::Weekly,
            &crate::models::quota::ModelQuota {
                name: "3p-weekly".to_string(),
                display_name: None,
                percentage: 0,
                reset_time: wk_future.clone(),
            },
            base,
        );
        assert!(!should_display_five_hour_bucket(Some(&wk_zero)));

        let wk_reset = project_bucket(
            BucketKind::Weekly,
            &crate::models::quota::ModelQuota {
                name: "3p-weekly".to_string(),
                display_name: None,
                percentage: 0,
                reset_time: past,
            },
            base,
        );
        assert!(wk_reset.is_reset);
        assert!(!should_display_five_hour_bucket(Some(&wk_reset)));

        let wk_active = project_bucket(
            BucketKind::Weekly,
            &crate::models::quota::ModelQuota {
                name: "3p-weekly".to_string(),
                display_name: None,
                percentage: 80,
                reset_time: wk_future,
            },
            base,
        );
        assert!(should_display_five_hour_bucket(Some(&wk_active)));

        let wk_fresh = project_bucket(
            BucketKind::Weekly,
            &crate::models::quota::ModelQuota {
                name: "3p-weekly".to_string(),
                display_name: None,
                percentage: 100,
                reset_time: String::new(),
            },
            base,
        );
        assert!(should_display_five_hour_bucket(Some(&wk_fresh)));
        assert!(should_display_five_hour_bucket(None));
    }
}
