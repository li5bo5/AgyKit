use crate::models::{quota::ModelQuota, Account};
use crate::modules::quota::{self, BucketKind};
use crate::modules::token_usage::{UsageSummary, UNATTRIBUTED_ACCOUNT_KEY};
use chrono::{Local, TimeZone};
use std::collections::HashMap;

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
    pub switching_stage: String,
    pub display_label: String,
    pub label_verified: bool,
    pub any_depleted: bool,
    pub gemini_weekly: QuotaSlotView,
    pub gemini_5h: QuotaSlotView,
    pub claude_weekly: QuotaSlotView,
    pub claude_5h: QuotaSlotView,
}

/// 按 RFC 3986 §2.3 对查询参数字节做无状态百分号编码（仅保留 `A-Z a-z 0-9 - . _ ~`）
fn encode_rfc3986_bytes(input: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() + 8);
    for &b in input {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

pub fn country_association_url(email: &str) -> String {
    let encoded = encode_rfc3986_bytes(email.trim().as_bytes());
    format!(
        "https://policies.google.com/country-association-form?source=policies-site&pageId=none&authuser={}&Email={}",
        encoded, encoded
    )
}

pub fn split_email(email: &str) -> (String, String) {
    match email.find('@') {
        Some(at) if at > 0 => (email[..at].to_string(), email[at..].to_string()),
        _ => (email.to_string(), String::new()),
    }
}

fn projection_to_slot_view(proj: &quota::BucketProjection) -> QuotaSlotView {
    if proj.is_reset {
        QuotaSlotView {
            present: true,
            percentage: 100,
            text: "100%".to_string(),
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
    }
}

/// 返回周额度展示槽位及原始投影，供同组 5h 槽位判断是否隐藏
fn to_weekly_slot(
    model: Option<&ModelQuota>,
    now_ts: i64,
) -> (QuotaSlotView, Option<quota::BucketProjection>) {
    let Some(m) = model else {
        return (QuotaSlotView::default(), None);
    };
    let proj = quota::project_bucket(BucketKind::Weekly, m, now_ts);
    let slot = projection_to_slot_view(&proj);
    (slot, Some(proj))
}

/// 同组周额度耗尽（0%）或处于「已重置」待切号同步态时，5h 限额不生效，直接隐藏（`present: false`）
fn to_five_hour_slot(
    model: Option<&ModelQuota>,
    weekly_proj: Option<&quota::BucketProjection>,
    now_ts: i64,
) -> QuotaSlotView {
    if !quota::should_display_five_hour_bucket(weekly_proj) {
        return QuotaSlotView::default();
    }
    let Some(m) = model else {
        return QuotaSlotView::default();
    };
    let proj = quota::project_bucket(BucketKind::FiveHour, m, now_ts);
    projection_to_slot_view(&proj)
}

pub fn build_account_cards(
    accounts: &[Account],
    current_id: Option<&str>,
    switching_id: Option<&str>,
    switching_stage: Option<&str>,
) -> Vec<AccountCardView> {
    build_account_cards_inner(
        accounts,
        current_id,
        switching_id,
        switching_stage,
        chrono::Utc::now().timestamp(),
    )
}

#[cfg(test)]
pub fn build_account_cards_at(
    accounts: &[Account],
    current_id: Option<&str>,
    switching_id: Option<&str>,
    now_ts: i64,
) -> Vec<AccountCardView> {
    build_account_cards_inner(accounts, current_id, switching_id, None, now_ts)
}

fn build_account_cards_inner(
    accounts: &[Account],
    current_id: Option<&str>,
    switching_id: Option<&str>,
    switching_stage: Option<&str>,
    now_ts: i64,
) -> Vec<AccountCardView> {
    let label_states = quota::resolve_account_label_states(accounts);

    accounts
        .iter()
        .map(|acc| {
            let is_current = current_id == Some(acc.id.as_str());
            let is_switching = switching_id == Some(acc.id.as_str());
            let (email_prefix, email_domain) = split_email(&acc.email);

            let (display_label, label_verified) = label_states
                .get(&acc.id)
                .map(|st| (st.display_label.clone(), st.verified))
                .unwrap_or_else(|| ("Free".to_string(), true));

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

            let weekly_slots = [&gemini_weekly, &claude_weekly];
            let has_weekly = weekly_slots.iter().any(|s| s.present);
            let any_depleted = has_weekly
                && weekly_slots
                    .iter()
                    .filter(|s| s.present)
                    .all(|s| s.depleted);

            AccountCardView {
                id: acc.id.clone(),
                email: acc.email.clone(),
                email_prefix,
                email_domain,
                enabled: acc.enabled || is_current,
                is_current,
                is_switching,
                switching_stage: if is_switching {
                    switching_stage
                        .filter(|s| !s.is_empty())
                        .unwrap_or("切换中...")
                        .to_string()
                } else {
                    String::new()
                },
                display_label,
                label_verified,
                any_depleted,
                gemini_weekly,
                gemini_5h,
                claude_weekly,
                claude_5h,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageOverviewView {
    pub has_data: bool,
    pub baseline_ready: bool,
    pub actual_compact: String,
    pub actual_exact: String,
    pub calls_text: String,
    pub uncached_text: String,
    pub cached_text: String,
    pub think_text: String,
    pub out_text: String,
    pub cache_hit_text: String,
    pub cache_hit_ratio: f32,
    pub think_share_text: String,
    pub total_with_cache_text: String,
    pub sync_status_text: String,
    pub error_text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageModelView {
    pub model_name: String,
    pub actual_text: String,
    pub share_text: String,
    pub detail_text: String,
    pub is_unknown: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageAccountGroupView {
    pub account_key: String,
    pub title: String,
    pub badge: String,
    pub is_current: bool,
    pub is_unattributed: bool,
    pub collapsed: bool,
    pub actual_text: String,
    pub share_text: String,
    pub share_ratio: f32,
    pub summary_text: String,
    pub models: Vec<UsageModelView>,
}

pub fn format_token_compact(n: u64) -> String {
    const K: f64 = 1_000.0;
    const M: f64 = 1_000_000.0;
    const B: f64 = 1_000_000_000.0;
    let v = n as f64;
    if v >= B {
        format!("{:.2}B", v / B)
    } else if v >= 100.0 * M {
        format!("{:.1}M", v / M)
    } else if v >= M {
        format!("{:.2}M", v / M)
    } else if v >= 100.0 * K {
        format!("{:.0}K", v / K)
    } else if v >= K {
        format!("{:.1}K", v / K)
    } else {
        n.to_string()
    }
}

pub fn format_token_exact(n: u64) -> String {
    let raw = n.to_string();
    let len = raw.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in raw.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_sync_status_text(epoch_sec: u64, syncing: bool, baseline_ready: bool) -> String {
    if syncing {
        if baseline_ready {
            return "增量同步中...".to_string();
        }
        return "首次后台扫描中...".to_string();
    }
    if epoch_sec == 0 {
        return "等待后台同步".to_string();
    }
    let sec = i64::try_from(epoch_sec).unwrap_or(0);
    if let Some(dt) = Local.timestamp_opt(sec, 0).single() {
        format!("已同步 · {}", dt.format("%H:%M:%S"))
    } else {
        "已同步".to_string()
    }
}

pub fn build_usage_view(
    summary: &UsageSummary,
    accounts: &[Account],
    current_account_id: Option<&str>,
    collapsed_overrides: &HashMap<String, bool>,
) -> (UsageOverviewView, Vec<UsageAccountGroupView>) {
    let t = &summary.total;
    let actual = t.actual_tokens();
    let total_with_cache = t.total_with_cache();
    let has_data = total_with_cache > 0 || t.call_count > 0;
    let cache_hit_opt = t.cache_hit_pct();
    let (cache_hit_text, cache_hit_ratio) = match cache_hit_opt {
        Some(pct) => (format!("{:.1}%", pct), (pct / 100.0).clamp(0.0, 1.0) as f32),
        None => ("--".to_string(), 0.0),
    };
    let gen_total = t.think.saturating_add(t.out);
    let think_share_text = if gen_total > 0 && t.think > 0 {
        format!("占生成 {:.0}%", (t.think as f64 / gen_total as f64) * 100.0)
    } else {
        String::new()
    };

    let error_text = summary
        .load_error
        .as_ref()
        .map(|e| format!("账本读取熔断保护（未覆盖原文件）：{}", e))
        .unwrap_or_default();

    let overview = UsageOverviewView {
        has_data,
        baseline_ready: summary.baseline_initialized,
        actual_compact: format_token_compact(actual),
        actual_exact: format_token_exact(actual),
        calls_text: if has_data {
            format!("共 {} 次调用", format_token_exact(t.call_count))
        } else if summary.baseline_initialized {
            "当前周期暂无调用".to_string()
        } else {
            "正在扫描本地会话...".to_string()
        },
        uncached_text: format_token_compact(t.uncached_in),
        cached_text: format_token_compact(t.cached_in),
        think_text: format_token_compact(t.think),
        out_text: format_token_compact(t.out),
        cache_hit_text,
        cache_hit_ratio,
        think_share_text,
        total_with_cache_text: format_token_compact(total_with_cache),
        sync_status_text: format_sync_status_text(
            summary.last_synced_epoch_sec,
            summary.syncing,
            summary.baseline_initialized,
        ),
        error_text,
    };

    let label_states = quota::resolve_account_label_states(accounts);
    let recent_rank: HashMap<&str, usize> = summary
        .recent_account_order
        .iter()
        .enumerate()
        .map(|(idx, key)| (key.as_str(), idx))
        .collect();
    let usage_by_key: HashMap<&str, &crate::modules::token_usage::AccountUsageGroup> = summary
        .account_groups
        .iter()
        .map(|g| (g.account_key.as_str(), g))
        .collect();

    let build_group_view = |account_key: String,
                            title: String,
                            badge: String,
                            is_current: bool,
                            is_unattributed: bool,
                            usage_opt: Option<&crate::modules::token_usage::AccountUsageGroup>|
     -> UsageAccountGroupView {
        let collapsed = collapsed_overrides
            .get(&account_key)
            .copied()
            .unwrap_or(!is_current);

        if let Some(group) = usage_opt {
            let b = &group.bucket;
            let cache_part = match b.cache_hit_pct() {
                Some(pct) => format!("缓存 {} ({:.1}%)", format_token_compact(b.cached_in), pct),
                None => format!("缓存 {}", format_token_compact(b.cached_in)),
            };
            let summary_text = format!(
                "未缓存 {} · {} · 思考 {} · 输出 {} · {} 次",
                format_token_compact(b.uncached_in),
                cache_part,
                format_token_compact(b.think),
                format_token_compact(b.out),
                format_token_exact(b.call_count)
            );
            let models: Vec<UsageModelView> = group
                .models
                .iter()
                .map(|m| {
                    let mb = &m.bucket;
                    let m_cache = match mb.cache_hit_pct() {
                        Some(pct) => {
                            format!("缓存 {} ({:.0}%)", format_token_compact(mb.cached_in), pct)
                        }
                        None => "无缓存".to_string(),
                    };
                    let detail_text = format!(
                        "未缓存 {} · {} · 思考 {} · 输出 {} · {} 次",
                        format_token_compact(mb.uncached_in),
                        m_cache,
                        format_token_compact(mb.think),
                        format_token_compact(mb.out),
                        format_token_exact(mb.call_count)
                    );
                    UsageModelView {
                        model_name: m.model_name.clone(),
                        actual_text: format_token_compact(mb.actual_tokens()),
                        share_text: format!("{:.1}%", m.share_of_account_pct),
                        detail_text,
                        is_unknown: m.is_unknown_model,
                    }
                })
                .collect();

            UsageAccountGroupView {
                account_key,
                title,
                badge,
                is_current,
                is_unattributed,
                collapsed,
                actual_text: format_token_compact(b.actual_tokens()),
                share_text: format!("占比 {:.1}%", group.share_pct),
                share_ratio: (group.share_pct / 100.0).clamp(0.0, 1.0) as f32,
                summary_text,
                models,
            }
        } else {
            UsageAccountGroupView {
                account_key,
                title,
                badge,
                is_current,
                is_unattributed,
                collapsed,
                actual_text: "0".to_string(),
                share_text: "占比 0.0%".to_string(),
                share_ratio: 0.0,
                summary_text: "未缓存 0 · 缓存 0 · 思考 0 · 输出 0 · 0 次".to_string(),
                models: Vec::new(),
            }
        }
    };

    // 纳入当前账号池全部账号（0 消耗周期补零展示），按「使用中置顶 → 最近使用顺序 → 最近切换/使用时间降序 → 池顺位」排序
    struct PoolAccountEntry {
        is_current: bool,
        timeline_rank: usize,
        last_used_ts: i64,
        pool_idx: usize,
        view: UsageAccountGroupView,
    }

    let mut pool_entries: Vec<PoolAccountEntry> = Vec::with_capacity(accounts.len());
    let mut pool_keys = std::collections::HashSet::with_capacity(accounts.len());
    for (pool_idx, acc) in accounts.iter().enumerate() {
        let key = acc.email.trim().to_ascii_lowercase();
        if key.is_empty() || !pool_keys.insert(key.clone()) {
            continue;
        }
        let badge = label_states
            .get(&acc.id)
            .map(|s| s.display_label.clone())
            .unwrap_or_default();
        let is_current = current_account_id == Some(acc.id.as_str());
        let timeline_rank = recent_rank.get(key.as_str()).copied().unwrap_or(usize::MAX);
        let last_used_ts = acc.last_switched_at.unwrap_or(acc.last_used);
        let usage_opt = usage_by_key.get(key.as_str()).copied();
        let view = build_group_view(key, acc.email.clone(), badge, is_current, false, usage_opt);
        pool_entries.push(PoolAccountEntry {
            is_current,
            timeline_rank,
            last_used_ts,
            pool_idx,
            view,
        });
    }

    pool_entries.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| a.timeline_rank.cmp(&b.timeline_rank))
            .then_with(|| b.last_used_ts.cmp(&a.last_used_ts))
            .then_with(|| a.pool_idx.cmp(&b.pool_idx))
    });

    let mut account_groups: Vec<UsageAccountGroupView> =
        pool_entries.into_iter().map(|e| e.view).collect();

    // 追加已不在当前账号池但周期内存在消耗的历史账号（按最近使用顺序，再按实际消耗降序）
    let mut historical: Vec<(usize, u64, UsageAccountGroupView)> = Vec::new();
    let mut unattributed_view: Option<UsageAccountGroupView> = None;
    for group in &summary.account_groups {
        if group.account_key == UNATTRIBUTED_ACCOUNT_KEY {
            unattributed_view = Some(build_group_view(
                group.account_key.clone(),
                "未归属（历史存量 / 离线）".to_string(),
                String::new(),
                false,
                true,
                Some(group),
            ));
            continue;
        }
        if pool_keys.contains(&group.account_key) {
            continue;
        }
        let rank = recent_rank
            .get(group.account_key.as_str())
            .copied()
            .unwrap_or(usize::MAX);
        let view = build_group_view(
            group.account_key.clone(),
            group.account_key.clone(),
            String::new(),
            false,
            false,
            Some(group),
        );
        historical.push((rank, group.bucket.actual_tokens(), view));
    }
    historical.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    account_groups.extend(historical.into_iter().map(|(_, _, v)| v));

    if let Some(unattr) = unattributed_view {
        account_groups.push(unattr);
    }

    (overview, account_groups)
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
    fn rfc3986_percent_encoding_and_country_url_handle_reserved_and_utf8_bytes() {
        assert_eq!(
            encode_rfc3986_bytes(b"Az09-._~"),
            "Az09-._~"
        );
        assert_eq!(
            encode_rfc3986_bytes("alice+tag@gmail.com".as_bytes()),
            "alice%2Btag%40gmail.com"
        );
        assert_eq!(
            encode_rfc3986_bytes("a b&c=d#e/f".as_bytes()),
            "a%20b%26c%3Dd%23e%2Ff"
        );
        assert_eq!(
            encode_rfc3986_bytes("中".as_bytes()),
            "%E4%B8%AD"
        );
        assert_eq!(
            country_association_url("  user+1@gmail.com  "),
            "https://policies.google.com/country-association-form?source=policies-site&pageId=none&authuser=user%2B1%40gmail.com&Email=user%2B1%40gmail.com"
        );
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
        assert!(!c.is_current);
        assert!(c.enabled);
        assert_eq!(c.gemini_weekly.text, "40%");
        assert_eq!(c.gemini_weekly.reset_text, " (3d5h)");
        assert_eq!(c.gemini_5h.text, "60%");
        assert_eq!(c.gemini_5h.reset_text, " (4h23min)");
        assert_eq!(c.claude_weekly.text, "20%");
        assert_eq!(c.claude_weekly.reset_text, " (15h53min)");
        assert_eq!(c.claude_5h.percentage, 100);
        assert_eq!(c.claude_5h.text, "100%");
        assert_eq!(c.claude_5h.reset_text, " (已重置)");
        assert!(!c.claude_5h.depleted);
        assert!(!c.any_depleted);
    }

    #[test]
    fn label_verification_and_disabled_state_reflect_local_truth() {
        let mut acc = sample_account("a2", "mismatch@gmail.com");
        acc.custom_label = Some("Ultra".to_string());
        let mut q = QuotaData::new();
        q.subscription_tier = Some("FREE".to_string());
        q.add_model("gemini-weekly".to_string(), None, 100, String::new());
        acc.quota = Some(q);

        let mut paused = sample_account("a3", "paused@gmail.com");
        paused.enabled = false;

        let cards = build_account_cards_at(&[acc, paused], Some("a2"), None, 1000);
        assert!(cards[0].is_current);
        assert!(cards[0].enabled);
        assert_eq!(cards[0].display_label, "Ultra");
        assert!(!cards[0].label_verified);

        assert!(!cards[1].is_current);
        assert!(!cards[1].enabled);
    }

    #[test]
    fn weekly_zero_and_weekly_reset_hide_five_hour_slot() {
        let base = 1_700_000_000i64;
        let past = chrono::DateTime::from_timestamp(base - 60, 0)
            .unwrap()
            .to_rfc3339();
        let wk_future = chrono::DateTime::from_timestamp(base + 5 * 86400 + 18 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let mut acc = sample_account("a4", "capped@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 0, wk_future);
        q.add_model("gemini-5h".to_string(), None, 100, past.clone());
        q.add_model("3p-weekly".to_string(), None, 0, past);
        q.add_model("3p-5h".to_string(), None, 88, String::new());
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, base);
        let c = &cards[0];
        assert!(c.gemini_weekly.present);
        assert!(c.gemini_weekly.depleted);
        assert_eq!(c.gemini_weekly.text, "0%");
        assert!(!c.gemini_5h.present);

        assert!(c.claude_weekly.present);
        assert!(!c.claude_weekly.depleted);
        assert_eq!(c.claude_weekly.text, "100%");
        assert_eq!(c.claude_weekly.reset_text, " (已重置)");
        assert!(!c.claude_5h.present);
        assert!(!c.any_depleted);
    }

    #[test]
    fn any_depleted_true_when_both_weekly_groups_zero() {
        let base = 1_700_000_000i64;
        let wk_future = chrono::DateTime::from_timestamp(base + 3 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let mut acc = sample_account("d1", "both-zero@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 0, wk_future.clone());
        q.add_model("3p-weekly".to_string(), None, 0, wk_future);
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, base);
        assert!(cards[0].any_depleted);
        assert!(cards[0].gemini_weekly.depleted);
        assert!(cards[0].claude_weekly.depleted);
    }

    #[test]
    fn any_depleted_false_when_only_one_weekly_group_zero() {
        let base = 1_700_000_000i64;
        let wk_future = chrono::DateTime::from_timestamp(base + 3 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let h5_future = chrono::DateTime::from_timestamp(base + 3600, 0)
            .unwrap()
            .to_rfc3339();
        let mut acc = sample_account("d2", "one-zero@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 0, wk_future.clone());
        q.add_model("3p-weekly".to_string(), None, 60, wk_future);
        q.add_model("3p-5h".to_string(), None, 0, h5_future);
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, base);
        assert!(!cards[0].any_depleted);
        assert!(cards[0].gemini_weekly.depleted);
        assert!(cards[0].claude_5h.depleted);
    }

    #[test]
    fn any_depleted_true_when_single_weekly_group_zero() {
        let base = 1_700_000_000i64;
        let wk_future = chrono::DateTime::from_timestamp(base + 2 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let mut acc = sample_account("d3", "single-zero@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 0, wk_future);
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, base);
        assert!(cards[0].any_depleted);
        assert!(cards[0].gemini_weekly.depleted);
        assert!(!cards[0].claude_weekly.present);
    }

    #[test]
    fn any_depleted_false_when_weekly_already_reset() {
        let base = 1_700_000_000i64;
        let past = chrono::DateTime::from_timestamp(base - 60, 0)
            .unwrap()
            .to_rfc3339();
        let mut acc = sample_account("d4", "reset-wk@gmail.com");
        let mut q = QuotaData::new();
        q.add_model("gemini-weekly".to_string(), None, 0, past.clone());
        q.add_model("3p-weekly".to_string(), None, 0, past);
        acc.quota = Some(q);

        let cards = build_account_cards_at(&[acc], None, None, base);
        assert!(!cards[0].any_depleted);
        assert!(!cards[0].gemini_weekly.depleted);
        assert!(!cards[0].claude_weekly.depleted);
    }

    #[test]
    fn token_formatters_output_compact_and_comma_exact_values() {
        assert_eq!(format_token_compact(0), "0");
        assert_eq!(format_token_compact(999), "999");
        assert_eq!(format_token_compact(1_250), "1.2K");
        assert_eq!(format_token_compact(128_400), "128K");
        assert_eq!(format_token_compact(1_420_000), "1.42M");
        assert_eq!(format_token_compact(2_350_000_000), "2.35B");
        assert_eq!(format_token_exact(0), "0");
        assert_eq!(format_token_exact(1_420_512), "1,420,512");
    }

    #[test]
    fn usage_view_defaults_only_active_account_expanded_and_preserves_overrides() {
        use crate::modules::token_usage::{
            AccountModelUsage, AccountUsageGroup, TokenBucket, UsageRange, UsageSummary,
        };

        let acc_active = sample_account("id1", "active@gmail.com");
        let acc_other = sample_account("id2", "other@gmail.com");
        let bucket = TokenBucket {
            uncached_in: 1000,
            cached_in: 500,
            think: 100,
            out: 200,
            call_count: 3,
        };
        let summary = UsageSummary {
            range: UsageRange::Today,
            total: bucket.clone(),
            account_groups: vec![
                AccountUsageGroup {
                    account_key: "active@gmail.com".to_string(),
                    bucket: bucket.clone(),
                    share_pct: 50.0,
                    models: vec![AccountModelUsage {
                        model_name: "Gemini 4 Carbon".to_string(),
                        bucket: bucket.clone(),
                        share_of_account_pct: 100.0,
                        is_unknown_model: false,
                    }],
                },
                AccountUsageGroup {
                    account_key: "other@gmail.com".to_string(),
                    bucket: bucket.clone(),
                    share_pct: 50.0,
                    models: vec![AccountModelUsage {
                        model_name: "Claude Opus 5.5".to_string(),
                        bucket,
                        share_of_account_pct: 100.0,
                        is_unknown_model: false,
                    }],
                },
            ],
            recent_account_order: vec![
                "active@gmail.com".to_string(),
                "other@gmail.com".to_string(),
            ],
            baseline_initialized: true,
            last_synced_epoch_sec: 1_700_000_000,
            syncing: false,
            load_error: None,
        };

        let empty_overrides = HashMap::new();
        let (_, groups) = build_usage_view(
            &summary,
            &[acc_active.clone(), acc_other.clone()],
            Some("id1"),
            &empty_overrides,
        );
        assert_eq!(groups.len(), 2);
        assert!(!groups[0].collapsed);
        assert!(groups[1].collapsed);

        let mut overrides = HashMap::new();
        overrides.insert("active@gmail.com".to_string(), true);
        overrides.insert("other@gmail.com".to_string(), false);
        let (_, groups_overridden) = build_usage_view(
            &summary,
            &[acc_active, acc_other],
            Some("id1"),
            &overrides,
        );
        assert!(groups_overridden[0].collapsed);
        assert!(!groups_overridden[1].collapsed);
    }

    #[test]
    fn usage_view_lists_all_pool_accounts_in_mru_order_with_zero_placeholder() {
        use crate::modules::token_usage::{
            AccountModelUsage, AccountUsageGroup, TokenBucket, UsageRange, UsageSummary,
        };

        let mut acc_a = sample_account("a", "a@gmail.com");
        acc_a.last_switched_at = Some(100);
        let mut acc_b = sample_account("b", "b@gmail.com");
        acc_b.last_switched_at = Some(200);
        let mut acc_c = sample_account("c", "c@gmail.com");
        acc_c.last_switched_at = Some(300);

        let big_bucket = TokenBucket {
            uncached_in: 50_000,
            cached_in: 10_000,
            think: 1_000,
            out: 2_000,
            call_count: 10,
        };
        let summary = UsageSummary {
            range: UsageRange::Today,
            total: big_bucket.clone(),
            account_groups: vec![AccountUsageGroup {
                account_key: "a@gmail.com".to_string(),
                bucket: big_bucket.clone(),
                share_pct: 100.0,
                models: vec![AccountModelUsage {
                    model_name: "Gemini 4 Carbon".to_string(),
                    bucket: big_bucket,
                    share_of_account_pct: 100.0,
                    is_unknown_model: false,
                }],
            }],
            recent_account_order: vec![
                "c@gmail.com".to_string(),
                "b@gmail.com".to_string(),
                "a@gmail.com".to_string(),
            ],
            baseline_initialized: true,
            last_synced_epoch_sec: 1_700_000_000,
            syncing: false,
            load_error: None,
        };

        let (_, groups) = build_usage_view(
            &summary,
            &[acc_a, acc_b, acc_c],
            Some("c"),
            &HashMap::new(),
        );
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].account_key, "c@gmail.com");
        assert!(groups[0].is_current);
        assert_eq!(groups[0].actual_text, "0");
        assert!(groups[0].models.is_empty());

        assert_eq!(groups[1].account_key, "b@gmail.com");
        assert!(!groups[1].is_current);
        assert_eq!(groups[1].actual_text, "0");

        assert_eq!(groups[2].account_key, "a@gmail.com");
        assert_eq!(groups[2].actual_text, "53.0K");
        assert_eq!(groups[2].models.len(), 1);
    }
}
