//! 纯本地配额投影、健康状态枚举、身份标签核验与自动切号选号模块（零外部云端网络请求）

use crate::models::QuotaData;
use chrono::Utc;

/// 账号运行状态 3 枚举（全链路单一事实源：Slint 主界面 / `/acc` / Telegram）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountHealthState {
    Active,
    Dormant,
    Disabled,
}

impl AccountHealthState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "活跃中",
            Self::Dormant => "休眠中",
            Self::Disabled => "已停用",
        }
    }
}

/// 额度窗口类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketKind {
    FiveHour,
    Weekly,
}

/// 视图投影层计算出的单个额度桶展示状态（绝不覆写磁盘原始百分比与 reset_time）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketProjection {
    pub percentage: i32,
    pub is_reset: bool,
    pub countdown_text: String,
    pub inline_summary: String,
}

/// 解析账号统一的本地 3 态状态枚举（活跃中 / 休眠中 / 已停用）
pub fn resolve_account_health_state(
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

/// 将单桶剩余额度与官方预计重置时间投影为展示结构（跨过 reset_time 零网络请求自动标“已重置”）
pub fn project_bucket(
    kind: BucketKind,
    slot: &crate::models::quota::ModelQuota,
    now_ts: i64,
) -> BucketProjection {
    let prefix = match kind {
        BucketKind::FiveHour => "5h",
        BucketKind::Weekly => "Week",
    };
    let reset_ts = chrono::DateTime::parse_from_rfc3339(slot.reset_time.trim())
        .ok()
        .map(|dt| dt.timestamp());

    if let Some(ts) = reset_ts {
        if now_ts >= ts {
            return BucketProjection {
                percentage: 100,
                is_reset: true,
                countdown_text: "已重置".to_string(),
                inline_summary: format!("{} 已重置", prefix),
            };
        }
        let remain = (ts - now_ts).max(0);
        let countdown_text = format_duration_for_bucket(kind, remain);
        let pct = slot.percentage.clamp(0, 100);
        return BucketProjection {
            percentage: pct,
            is_reset: false,
            inline_summary: format!("{} {}% ({})", prefix, pct, countdown_text),
            countdown_text,
        };
    }

    let pct = slot.percentage.clamp(0, 100);
    BucketProjection {
        percentage: pct,
        is_reset: false,
        countdown_text: String::new(),
        inline_summary: format!("{} {}%", prefix, pct),
    }
}

/// 判断在给定同组周额度投影状态下，5h 限额是否生效并需要展示：
/// 当同组周额度耗尽（`percentage <= 0`）或处于「已重置」休眠态（`is_reset`）时，5h 限额停止生效/待切号同步，统一隐藏不展示。
pub fn should_display_five_hour_bucket(weekly_proj: Option<&BucketProjection>) -> bool {
    !weekly_proj.is_some_and(|w| w.is_reset || w.percentage <= 0)
}

/// 格式化剩余重置时间：
/// - 5h：`4h23min`（不足 1 小时显示 `23min`）
/// - Week：≥ 1 天显示 `3d5h`，< 1 天显示 `15h53min`（不足 1 小时显示 `53min`）
pub fn format_duration_for_bucket(kind: BucketKind, remain_secs: i64) -> String {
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

/// 自动切号触发时检测到的实际耗尽模型组
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExhaustedQuotaTarget {
    Gemini,
    Claude,
    Both,
}

impl ExhaustedQuotaTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini",
            Self::Claude => "Claude",
            Self::Both => "Gemini+Claude",
        }
    }
}

/// 自动切号优选候选结果（轻量结构，避免克隆整包凭据快照，附带可读决策原因）
#[derive(Debug, Clone)]
pub struct AutoRotateSelection {
    pub account_id: String,
    pub account_email: String,
    pub target: ExhaustedQuotaTarget,
    pub reason: String,
}

/// 检测当前账号在指定自动切号模式下是否触发归零，并返回实际耗尽的目标模型组
pub fn detect_exhausted_target_for_mode(
    quota: &QuotaData,
    mode: &str,
    now_ts: i64,
) -> Option<ExhaustedQuotaTarget> {
    let normalized = mode.trim().to_ascii_lowercase();
    if normalized == "off" || normalized.is_empty() {
        return None;
    }
    let d = extract_display_quotas(quota);
    let group_zero = |h5: Option<&crate::models::quota::ModelQuota>,
                      wk: Option<&crate::models::quota::ModelQuota>|
     -> bool {
        let h5_zero = h5.is_some_and(|s| {
            let p = project_bucket(BucketKind::FiveHour, s, now_ts);
            !p.is_reset && p.percentage <= 0
        });
        let wk_zero = wk.is_some_and(|s| {
            let p = project_bucket(BucketKind::Weekly, s, now_ts);
            !p.is_reset && p.percentage <= 0
        });
        h5_zero || wk_zero
    };

    let gemini_zero = group_zero(d.gemini_5h.as_ref(), d.gemini_weekly.as_ref());
    let claude_zero = group_zero(d.claude_5h.as_ref(), d.claude_weekly.as_ref());
    match normalized.as_str() {
        "gemini" => gemini_zero.then_some(ExhaustedQuotaTarget::Gemini),
        "claude" => claude_zero.then_some(ExhaustedQuotaTarget::Claude),
        "both" => match (gemini_zero, claude_zero) {
            (true, true) => Some(ExhaustedQuotaTarget::Both),
            (true, false) => Some(ExhaustedQuotaTarget::Gemini),
            (false, true) => Some(ExhaustedQuotaTarget::Claude),
            (false, false) => None,
        },
        _ => None,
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
    let h5_ok = h5.is_none_or(|s| project_bucket(BucketKind::FiveHour, s, now_ts).percentage > 0);
    let wk_ok = wk.is_none_or(|s| project_bucket(BucketKind::Weekly, s, now_ts).percentage > 0);
    h5_ok && wk_ok
}

fn active_weekly_remain_secs(
    wk: Option<&crate::models::quota::ModelQuota>,
    now_ts: i64,
) -> Option<i64> {
    let slot = wk?;
    let reset_ts = chrono::DateTime::parse_from_rfc3339(slot.reset_time.trim())
        .ok()
        .map(|dt| dt.timestamp())?;
    (reset_ts > now_ts).then_some(reset_ts - now_ts)
}

/// 从已启用账号池中按目标模型组余量与防浪费策略挑选最优自动切号目标
pub fn select_best_auto_rotate_candidate(
    accounts: &[crate::models::Account],
    current_id: &str,
    target: ExhaustedQuotaTarget,
    now_ts: i64,
) -> Option<AutoRotateSelection> {
    let mut best: Option<((u8, u8, i64, usize), AutoRotateSelection)> = None;

    for (card_idx, acc) in accounts.iter().enumerate() {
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
        let g_wk_remain = active_weekly_remain_secs(d.gemini_weekly.as_ref(), now_ts);
        let c_wk_remain = active_weekly_remain_secs(d.claude_weekly.as_ref(), now_ts);

        let (group_tier, remain_secs, matched_desc) = match target {
            ExhaustedQuotaTarget::Gemini => {
                if !g_avail {
                    continue;
                }
                (0u8, g_wk_remain, "Gemini")
            }
            ExhaustedQuotaTarget::Claude => {
                if !c_avail {
                    continue;
                }
                (0u8, c_wk_remain, "Claude")
            }
            ExhaustedQuotaTarget::Both => {
                if g_avail && c_avail {
                    let sooner = match (g_wk_remain, c_wk_remain) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    (0u8, sooner, "Gemini+Claude")
                } else if g_avail {
                    (1u8, g_wk_remain, "Gemini")
                } else if c_avail {
                    (1u8, c_wk_remain, "Claude")
                } else {
                    continue;
                }
            }
        };

        let (urgency, remain_min_bucket, reason) = match remain_secs {
            Some(secs) => (
                0u8,
                secs / 60,
                format!(
                    "{} 有余量 · 周重置剩余 {}",
                    matched_desc,
                    format_duration_for_bucket(BucketKind::Weekly, secs)
                ),
            ),
            None => (
                1u8,
                i64::MAX,
                format!("{} 满额可用 · 卡片顺位 #{}", matched_desc, card_idx + 1),
            ),
        };

        let key = (group_tier, urgency, remain_min_bucket, card_idx);
        let should_replace = best.as_ref().is_none_or(|(best_key, _)| key < *best_key);
        if should_replace {
            best = Some((
                key,
                AutoRotateSelection {
                    account_id: acc.id.clone(),
                    account_email: acc.email.clone(),
                    target,
                    reason,
                },
            ));
        }
    }

    best.map(|(_, sel)| sel)
}

pub(crate) fn fraction_to_percentage(fraction: f64) -> i32 {
    ((fraction.clamp(0.0, 1.0) * 100.0) + 1e-6).floor() as i32
}

pub(crate) fn is_summary_bucket(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "3p-5h"
            | "claude:5h"
            | "3p-weekly"
            | "claude:weekly"
            | "gemini-5h"
            | "gemini:5h"
            | "gemini-weekly"
            | "gemini:weekly"
    )
}

/// 校准汇总分桶返回假 100%（无 resetTime）但同组实际模型已消耗/耗尽的情况
pub(crate) fn reconcile_summary_buckets_with_models(quota: &mut QuotaData) {
    type GroupRule = (&'static [&'static str], &'static [&'static str], fn(&str) -> bool);
    let rules: &[GroupRule] = &[
        (
            &["gemini-weekly", "gemini:weekly"],
            &["gemini-5h", "gemini:5h"],
            |lower| {
                lower.contains("gemini")
                    && !lower.contains("disabled")
                    && !lower.contains("sonar")
                    && !lower.contains("image")
            },
        ),
        (
            &["3p-weekly", "claude:weekly"],
            &["3p-5h", "claude:5h"],
            |lower| {
                (lower.contains("claude") || lower.contains("gpt"))
                    && !lower.contains("disabled")
                    && !lower.contains("sonar")
            },
        ),
    ];

    let ref_ts = if quota.last_updated > 0 {
        quota.last_updated
    } else {
        Utc::now().timestamp()
    };

    for (weekly_names, five_h_names, matcher) in rules {
        let min_model = quota
            .models
            .iter()
            .filter(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                !is_summary_bucket(&lower) && matcher(&lower)
            })
            .min_by(|a, b| {
                a.percentage
                    .cmp(&b.percentage)
                    .then_with(|| b.reset_time.trim().is_empty().cmp(&a.reset_time.trim().is_empty()))
                    .then_with(|| b.reset_time.cmp(&a.reset_time))
            })
            .cloned();

        let Some(min_model) = min_model else {
            continue;
        };
        if min_model.percentage >= 100 {
            continue;
        }

        let weekly_idx = quota.models.iter().position(|m| {
            let lower = m.name.trim().to_ascii_lowercase();
            weekly_names.iter().any(|target| lower == *target)
        });
        let five_h_idx = quota.models.iter().position(|m| {
            let lower = m.name.trim().to_ascii_lowercase();
            five_h_names.iter().any(|target| lower == *target)
        });

        let reset_ts = chrono::DateTime::parse_from_rfc3339(min_model.reset_time.trim())
            .ok()
            .map(|dt| dt.timestamp());
        let is_long_window = reset_ts.is_some_and(|ts| ts - ref_ts > 5 * 3600 + 300);

        if is_long_window {
            if let Some(w_idx) = weekly_idx {
                if quota.models[w_idx].percentage > min_model.percentage {
                    quota.models[w_idx].percentage = min_model.percentage;
                    if quota.models[w_idx].reset_time.trim().is_empty()
                        && !min_model.reset_time.trim().is_empty()
                    {
                        quota.models[w_idx].reset_time = min_model.reset_time.clone();
                    }
                }
            }
            continue;
        }

        let weekly_reflects = weekly_idx
            .is_some_and(|idx| quota.models[idx].percentage <= min_model.percentage);
        let five_h_reflects = five_h_idx
            .is_some_and(|idx| quota.models[idx].percentage <= min_model.percentage);
        if weekly_reflects || five_h_reflects {
            continue;
        }

        let weekly_missing_reset = weekly_idx
            .is_some_and(|idx| quota.models[idx].reset_time.trim().is_empty());
        if weekly_missing_reset {
            if let Some(w_idx) = weekly_idx {
                quota.models[w_idx].percentage = min_model.percentage;
                if !min_model.reset_time.trim().is_empty() {
                    quota.models[w_idx].reset_time = min_model.reset_time.clone();
                }
            }
        } else if let Some(h_idx) = five_h_idx {
            quota.models[h_idx].percentage = min_model.percentage;
            if quota.models[h_idx].reset_time.trim().is_empty()
                && !min_model.reset_time.trim().is_empty()
            {
                quota.models[h_idx].reset_time = min_model.reset_time.clone();
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DisplayQuotas {
    pub gemini_weekly: Option<crate::models::quota::ModelQuota>,
    pub gemini_5h: Option<crate::models::quota::ModelQuota>,
    pub claude_weekly: Option<crate::models::quota::ModelQuota>,
    pub claude_5h: Option<crate::models::quota::ModelQuota>,
}

/// 统一提取主窗口、`/acc` 与 Telegram 共用的周限额与 5h 限额分桶
pub(crate) fn extract_display_quotas(quota: &QuotaData) -> DisplayQuotas {
    let find_exact = |names: &[&str]| -> Option<crate::models::quota::ModelQuota> {
        quota
            .models
            .iter()
            .find(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                names.iter().any(|target| lower == *target)
            })
            .cloned()
    };

    let gemini_5h = find_exact(&["gemini-5h", "gemini:5h"]);
    let mut gemini_weekly = find_exact(&["gemini-weekly", "gemini:weekly"]);
    let claude_5h = find_exact(&["3p-5h", "claude:5h"]);
    let mut claude_weekly = find_exact(&["3p-weekly", "claude:weekly"]);

    if gemini_weekly.is_none() && gemini_5h.is_none() {
        gemini_weekly = quota
            .models
            .iter()
            .filter(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                !is_summary_bucket(&lower)
                    && lower.contains("gemini")
                    && !lower.contains("disabled")
                    && !lower.contains("image")
                    && !lower.contains("sonar")
            })
            .min_by_key(|m| m.percentage)
            .cloned();
    }

    if claude_weekly.is_none() && claude_5h.is_none() {
        claude_weekly = quota
            .models
            .iter()
            .filter(|m| {
                let lower = m.name.trim().to_ascii_lowercase();
                !is_summary_bucket(&lower)
                    && (lower.contains("claude")
                        || lower.contains("sonnet")
                        || lower.contains("opus")
                        || lower.contains("gpt"))
                    && !lower.contains("disabled")
                    && !lower.contains("sonar")
            })
            .min_by_key(|m| m.percentage)
            .cloned();
    }

    DisplayQuotas {
        gemini_weekly,
        gemini_5h,
        claude_weekly,
        claude_5h,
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
        matches!(
            m.name.trim().to_ascii_lowercase().as_str(),
            "gemini-5h" | "gemini:5h" | "3p-5h" | "claude:5h" | "3p-weekly" | "claude:weekly"
        )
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
    match raw.map(str::trim).unwrap_or("").to_ascii_lowercase().as_str() {
        "ultra" => Some("Ultra"),
        "pro" => Some("Pro"),
        "pixel" => Some("Pixel"),
        "edu" => Some("Edu"),
        "free" => Some("Free"),
        _ => None,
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

fn has_claude_model_capability(quota: &QuotaData) -> bool {
    quota.models.iter().any(|m| {
        let lower = m.name.trim().to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "3p-weekly" | "claude:weekly" | "3p-5h" | "claude:5h"
        ) || (!is_summary_bucket(&lower)
            && !lower.contains("disabled")
            && (lower.contains("claude") || lower.contains("opus") || lower.contains("sonnet")))
    })
}

/// 根据单账号自身读取到的模型开放情况、模型锁态与额度分桶独立判定真实权益档位
pub(crate) fn resolve_single_account_actual_tier(quota: &QuotaData) -> &'static str {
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

/// 综合解析全部账号的展示标签、真实权益档位与红绿核验结果（单账号独立核验，互不干扰）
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
            None,
        );
        let mut acc = crate::models::Account::new("id1".into(), "u@test.com".into(), token);
        assert_eq!(resolve_account_health_state(&acc, true), AccountHealthState::Active);
        assert_eq!(resolve_account_health_state(&acc, false), AccountHealthState::Dormant);
        acc.enabled = false;
        assert_eq!(resolve_account_health_state(&acc, false), AccountHealthState::Disabled);
        assert_eq!(resolve_account_health_state(&acc, true), AccountHealthState::Active);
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
            let token = TokenData::new("a".into(), "r".into(), 3600, Some(email.clone()), None, None);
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
            Some(ExhaustedQuotaTarget::Gemini)
        );
        // 启用的 Edu 账号周重置更早（11:00 < 12-01 10:00），按启用状态与防浪费策略应直接优选入选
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
        // 停用账号即便余量与重置更优也必须跳过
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
            &[cur.clone(), edu_enabled_sooner.clone(), pro_paused.clone(), pro_later_wk.clone()],
            "cur",
            ExhaustedQuotaTarget::Gemini,
            now,
        )
        .expect("should pick enabled edu_soon for Gemini");
        assert_eq!(picked_gemini.account_id, "edu_soon");

        // 当 Claude 耗尽时，无 Claude 分桶的账号自然不满足目标组余量，自动落到具备 Claude 余量的启用号
        let picked_claude = select_best_auto_rotate_candidate(
            &[cur, edu_enabled_sooner, pro_paused, pro_later_wk],
            "cur",
            ExhaustedQuotaTarget::Claude,
            now,
        )
        .expect("should pick pro_later_wk for Claude");
        assert_eq!(picked_claude.account_id, "pro_later_wk");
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
            let token = TokenData::new("a".into(), "r".into(), 3600, Some(email.clone()), None, None);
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
        let unlocked_labeled_edu =
            make("p3", "g1-pro-tier", Some(false), Some("Edu"), true, true);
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

        // 全池无任何受限 Edu 号时，所有无锁满血 Pro 号依然稳定绿标，互不污染
        let states_no_edu = resolve_account_label_states(&[
            p1.clone(),
            p2.clone(),
            unlocked_labeled_edu.clone(),
            free_ok.clone(),
        ]);
        assert!(states_no_edu["p1"].verified);
        assert_eq!(resolve_single_account_actual_tier(p1.quota.as_ref().unwrap()), "Pro");
        assert!(states_no_edu["p2"].verified);
        assert_eq!(resolve_single_account_actual_tier(p2.quota.as_ref().unwrap()), "Pro");
        // 无锁满血模型贴 Edu 标签 -> 严格按模型判定为 Pro，核验不符（false）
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

        // 1. 周额度耗尽为 0% -> 5h 停止生效，隐藏不展示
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

        // 2. 周额度到期或触发重置进入「已重置」休眠态 -> 保持隐藏 5h，等切到该号再同步双行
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

        // 3. 周额度 > 0% 正常使用期（含切换后同步的新周期 100% 无倒计时） -> 正常展示 5h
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
