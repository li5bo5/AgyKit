use super::{quota::QuotaData, token::TokenData};
use serde::{Deserialize, Serialize};

fn default_enabled_true() -> bool {
    true
}

/// 官方客户端本地登录态黑盒快照（系统凭据 + state.vscdb + app_storage.json），切号时优先原样恢复
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientAuthSnapshot {
    /// Windows Credential Manager `gemini:antigravity` 原文 JSON
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_credential_raw: Option<String>,
    /// `%USERPROFILE%\.gemini\jetski-standalone-oauth-token` 原文
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_token_raw: Option<String>,
    /// `%USERPROFILE%\.gemini\antigravity-cli\antigravity-oauth-token` 原文
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_token_raw: Option<String>,
    /// Windows Credential Manager `gemini:antigravity-unified` 原文 JSON（Antigravity v2.41.3+）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_credential_raw: Option<String>,
    /// `%USERPROFILE%\.gemini\jetski-standalone-oauth-token-unified` 原文（Antigravity v2.42.0+）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_fallback_token_raw: Option<String>,
    /// `%USERPROFILE%\.gemini\antigravity-cli\antigravity-oauth-token-unified` 原文（Antigravity v2.42.0+）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_cli_token_raw: Option<String>,
    /// `%USERPROFILE%\.gemini\antigravity-unified-session` 开关是否存在；None 表示历史单槽快照
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_session_flag: Option<bool>,
    /// `state.vscdb` 中 `antigravityUnifiedStateSync.oauthToken` 原始字节 Base64
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_db_oauth_token_b64: Option<String>,
    /// `state.vscdb` 中 `antigravityUnifiedStateSync.userStatus` 原始字节 Base64
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_db_user_status_b64: Option<String>,
    /// `state.vscdb` 中 `antigravityUnifiedStateSync.enterprisePreferences` 原始字节 Base64
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_db_enterprise_pref_b64: Option<String>,
    /// `app_storage.json` 中 `agy.onboarding.lastLoginUsername` 原值 JSON
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_storage_last_login_user: Option<serde_json::Value>,
    /// `app_storage.json` 中 `agy.onboarding.lastLoginIsGcpTos` 原值 JSON
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_storage_last_login_gcp_tos: Option<serde_json::Value>,
    #[serde(default)]
    pub captured_at: i64,
}

impl ClientAuthSnapshot {
    pub fn is_unified_active(&self) -> bool {
        let non_empty = |opt: &Option<String>| opt.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_unified = non_empty(&self.unified_credential_raw)
            || non_empty(&self.unified_fallback_token_raw);
        self.unified_session_flag.unwrap_or(has_unified) && has_unified
    }

    pub fn has_desktop_credentials(&self) -> bool {
        let non_empty = |opt: &Option<String>| opt.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_legacy = non_empty(&self.system_credential_raw)
            || non_empty(&self.fallback_token_raw);
        self.is_unified_active() || has_legacy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    /// 启用开关（默认 true；false 时跳过自动切号并拦截切号）
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// 手动身份标签：Ultra / Pro / Pixel / Edu / Free
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_label: Option<String>,
    /// 历史兼容字段，保留用于读取旧备份及 Telegram /acc 关键词匹配与展示
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub token: TokenData,
    /// 切号优先原样恢复；历史旧账号缺失时回退按 token 构造，切出时自动补全
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_snapshot: Option<ClientAuthSnapshot>,
    pub quota: Option<QuotaData>,
    pub created_at: i64,
    pub last_used: i64,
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
            token,
            auth_snapshot: None,
            quota: None,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountIndex {
    pub version: String,
    pub accounts: Vec<AccountSummary>,
    pub current_account_id: Option<String>,
}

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
