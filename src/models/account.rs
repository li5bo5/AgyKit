use super::{quota::QuotaData, token::TokenData};
use serde::{Deserialize, Serialize};

fn default_enabled_true() -> bool {
    true
}

/// 官方客户端三端完整本地登录态黑盒快照（随单账号密文存储，切号时原样原子恢复，0 Google 云端请求）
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
    /// 捕获时间戳（Unix 秒）
    #[serde(default)]
    pub captured_at: i64,
}

impl ClientAuthSnapshot {
    pub fn has_desktop_credentials(&self) -> bool {
        self.system_credential_raw
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .fallback_token_raw
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

/// 账号数据结构
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    /// 用户手动控制的启用开关（默认 true；false 时跳过自动切号并拦截切换）
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// 用户手动选择的身份标签（Ultra / Pro / Pixel / Edu / Free）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_label: Option<String>,
    /// 用户备注（底层保留用于兼容旧备份与 /acc 关键词匹配）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub token: TokenData,
    /// 官方客户端三端本地完整登录态快照（切号优先原样还原，旧账号缺失时平滑兼容并在切出时自动补全）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_snapshot: Option<ClientAuthSnapshot>,
    pub quota: Option<QuotaData>,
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
