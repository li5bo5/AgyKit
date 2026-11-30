use super::{quota::QuotaData, token::TokenData};
use serde::{Deserialize, Serialize};

fn default_enabled_true() -> bool {
    true
}

/// 账号数据结构
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    /// 用户手动控制的启用开关（默认 true；false 时跳过自动切号、隐藏胶囊项并拦截切换）
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// 用户手动选择的身份标签（Ultra / Pro / Pixel / Edu / Free）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_label: Option<String>,
    /// 用户备注
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// 仅保存了邮箱/备注、尚未完成 OAuth 的待授权卡片。
    #[serde(default)]
    pub pending_oauth: bool,
    pub token: TokenData,
    pub quota: Option<QuotaData>,
    /// 账号因认证失效（如 refresh_token 吊销）而被标记为禁用
    #[serde(default)]
    pub disabled: bool,
    /// 禁用原因说明
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// 禁用时间戳（Unix 秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<i64>,
    /// 最近一次配额错误信息
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_error: Option<QuotaErrorInfo>,
    pub created_at: i64,
    pub last_used: i64,
    /// 最近一次成功切换凭据的时间戳
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_switched_at: Option<i64>,
}

impl Account {
    pub fn new(id: String, email: String, token: TokenData) -> Self {
        let now = chrono::Utc::now().timestamp();
        Self {
            last_switched_at: None,
            id,
            email,
            name: None,
            enabled: true,
            custom_label: None,
            notes: None,
            pending_oauth: false,
            token,
            quota: None,
            disabled: false,
            disabled_reason: None,
            disabled_at: None,
            quota_error: None,
            created_at: now,
            last_used: now,
        }
    }

    pub fn update_last_used(&mut self) {
        self.last_used = chrono::Utc::now().timestamp();
    }

    pub fn update_quota(&mut self, quota: QuotaData) {
        self.quota = Some(quota);
    }

    /// Token 失效（invalid_grant）导致的禁用，刷新成功后可自动解除
    pub fn is_invalid_grant_disabled(&self) -> bool {
        self.disabled
            && self
                .disabled_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("invalid_grant"))
    }

    /// 清除禁用状态（三个字段一起重置）
    pub fn clear_disabled(&mut self) {
        self.disabled = false;
        self.disabled_reason = None;
        self.disabled_at = None;
    }
}

/// 配额错误信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaErrorInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<u16>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_url: Option<String>,
    pub timestamp: i64,
}

/// 账号索引数据（accounts.json）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountIndex {
    pub version: String,
    pub accounts: Vec<AccountSummary>,
    pub current_account_id: Option<String>,
}

/// 账号摘要信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    pub created_at: i64,
    pub last_used: i64,
}

impl AccountIndex {
    pub fn new() -> Self {
        Self {
            version: "2.0".to_string(),
            accounts: Vec::new(),
            current_account_id: None,
        }
    }
}

impl Default for AccountIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_account_json_without_enabled_defaults_to_true() {
        let legacy_json = r#"{
            "id": "acc_1",
            "email": "demo@example.com",
            "name": null,
            "token": {
                "access_token": "at",
                "refresh_token": "1//rt",
                "expires_in": 3600,
                "expiry_timestamp": 9999999999,
                "token_type": "Bearer"
            },
            "quota": null,
            "created_at": 1700000000,
            "last_used": 1700000000
        }"#;
        let parsed: Account = serde_json::from_str(legacy_json).expect("legacy json should parse");
        assert!(parsed.enabled);
    }
}
