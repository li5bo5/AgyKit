use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

const ENV_OAUTH_CLIENT_ID: &str = "AGYKIT_OAUTH_CLIENT_ID";
const ENV_OAUTH_CLIENT_SECRET: &str = "AGYKIT_OAUTH_CLIENT_SECRET";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const DEFAULT_OAUTH_CLIENT_KEY: &str = "antigravity_enterprise";
const TOKEN_REFRESH_SKEW_SECONDS: i64 = 900;
const NATIVE_OAUTH_USER_AGENT: &str = "vscode/1.X.X (Antigravity/4.3.0)";
const GOOGLE_CLIENT_ID_SUFFIX: &[u8] = b".apps.googleusercontent.com";
const GOOGLE_CLIENT_SECRET_PREFIX: &[u8] = b"GOCSPX-";
const GOOGLE_CLIENT_SECRET_LEN: usize = 35;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    mtime_secs: u64,
}

#[derive(Debug, Clone)]
struct DiscoveredOAuthConfig {
    asar_fp: Option<FileFingerprint>,
    ls_fp: Option<FileFingerprint>,
    client_ids: Vec<String>,
    client_secrets: Vec<String>,
    verified_pair: Option<(String, String)>,
}

static DISCOVERED_OAUTH_CACHE: LazyLock<Mutex<Option<DiscoveredOAuthConfig>>> =
    LazyLock::new(|| Mutex::new(None));

#[derive(Debug, Serialize, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: i64,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(skip)]
    pub oauth_client_key: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UserInfo {
    #[serde(default)]
    pub id: Option<String>,
    pub email: String,
    pub name: Option<String>,
    pub given_name: Option<String>,
    pub family_name: Option<String>,
}

impl UserInfo {
    pub fn get_display_name(&self) -> Option<String> {
        if let Some(name) = &self.name {
            if !name.trim().is_empty() {
                return Some(name.clone());
            }
        }

        match (&self.given_name, &self.family_name) {
            (Some(given), Some(family)) => Some(format!("{} {}", given, family)),
            (Some(given), None) => Some(given.clone()),
            (None, Some(family)) => Some(family.clone()),
            (None, None) => None,
        }
    }
}

fn normalize_oauth_client_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn resolve_oauth_client_key(preferred: Option<&str>) -> Result<String, String> {
    match preferred.map(normalize_oauth_client_key) {
        Some(key) if key == DEFAULT_OAUTH_CLIENT_KEY => Ok(key),
        Some(key) if key.is_empty() => Ok(DEFAULT_OAUTH_CLIENT_KEY.to_string()),
        Some(key) => Err(format!(
            "未知 OAuth client: {}，当前版本仅支持 {}",
            key, DEFAULT_OAUTH_CLIENT_KEY
        )),
        None => Ok(DEFAULT_OAUTH_CLIENT_KEY.to_string()),
    }
}

fn read_non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some(FileFingerprint {
        len: meta.len(),
        mtime_secs,
    })
}

fn is_client_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn is_valid_google_client_id(candidate: &str) -> bool {
    let Some(prefix) = candidate.strip_suffix(".apps.googleusercontent.com") else {
        return false;
    };
    let Some((digits, suffix)) = prefix.split_once('-') else {
        return false;
    };
    digits.len() >= 10
        && digits.bytes().all(|b| b.is_ascii_digit())
        && suffix.len() >= 10
        && suffix.bytes().all(is_client_id_char)
}

fn extract_google_client_ids_from_bytes(bytes: &[u8]) -> Vec<String> {
    let mut results = Vec::new();
    let suffix_len = GOOGLE_CLIENT_ID_SUFFIX.len();
    if bytes.len() < suffix_len + 20 {
        return results;
    }

    let mut pos = 0usize;
    while pos + suffix_len <= bytes.len() {
        let Some(rel) = bytes[pos..]
            .windows(suffix_len)
            .position(|w| w == GOOGLE_CLIENT_ID_SUFFIX)
        else {
            break;
        };
        let suffix_start = pos + rel;
        let mut start = suffix_start;
        let min_start = suffix_start.saturating_sub(64);
        while start > min_start && is_client_id_char(bytes[start - 1]) {
            start -= 1;
        }
        // Go 二进制字符串池无 \0 分隔，若前缀混入紧邻字符串字母，需定位到 10+ 位项目数字起点
        if let Some(id) = extract_clean_client_id_tail(&bytes[start..suffix_start + suffix_len]) {
            if !results.contains(&id) {
                results.push(id);
            }
        }
        pos = suffix_start + suffix_len;
    }
    results
}

fn extract_clean_client_id_tail(slice: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(slice).ok()?;
    let prefix = text.strip_suffix(".apps.googleusercontent.com")?;
    let dash_pos = prefix.find('-')?;
    let before_dash = &prefix[..dash_pos];
    let digit_start = before_dash
        .bytes()
        .rposition(|b| !b.is_ascii_digit())
        .map(|i| i + 1)
        .unwrap_or(0);
    let candidate = &text[digit_start..];
    if is_valid_google_client_id(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

/// 优先从官方 `resources/app.asar` 中提取个人账号（Personal accounts）OAuth Client ID
fn extract_personal_client_ids_from_asar_bytes(bytes: &[u8]) -> Vec<String> {
    let mut ordered = Vec::new();
    let text = String::from_utf8_lossy(bytes);
    if let Some(personal_pos) = text.find("Personal accounts") {
        let window_end = (personal_pos + 600).min(text.len());
        if let Some(slice) = text.get(personal_pos..window_end) {
            for id in extract_google_client_ids_from_bytes(slice.as_bytes()) {
                if !ordered.contains(&id) {
                    ordered.push(id);
                }
            }
        }
    }
    for id in extract_google_client_ids_from_bytes(bytes) {
        if !ordered.contains(&id) {
            ordered.push(id);
        }
    }
    ordered
}

/// 从字节流中提取精确 35 字节的 `GOCSPX-` OAuth Client Secret（适配 Go `.rodata` 无空字符分隔特征）
fn extract_google_client_secrets_from_bytes(bytes: &[u8]) -> Vec<String> {
    let mut results = Vec::new();
    if bytes.len() < GOOGLE_CLIENT_SECRET_LEN {
        return results;
    }
    let prefix_len = GOOGLE_CLIENT_SECRET_PREFIX.len();
    let mut pos = 0usize;
    while pos + GOOGLE_CLIENT_SECRET_LEN <= bytes.len() {
        let Some(rel) = bytes[pos..]
            .windows(prefix_len)
            .position(|w| w == GOOGLE_CLIENT_SECRET_PREFIX)
        else {
            break;
        };
        let hit = pos + rel;
        if hit + GOOGLE_CLIENT_SECRET_LEN <= bytes.len() {
            let candidate = &bytes[hit..hit + GOOGLE_CLIENT_SECRET_LEN];
            if candidate[prefix_len..].iter().all(|&b| is_client_id_char(b)) {
                if let Ok(secret) = std::str::from_utf8(candidate) {
                    let s = secret.to_string();
                    if !results.contains(&s) {
                        results.push(s);
                    }
                }
            }
        }
        pos = hit + prefix_len;
    }
    results
}

/// 流式分块扫描大文件（2MB 块 + 128 字节滑窗重叠），避免一次性把 200MB+ 二进制整块读入内存
fn scan_file_for_oauth_tokens(
    path: &Path,
    collect_ids: bool,
    collect_secrets: bool,
) -> Result<(Vec<String>, Vec<String>), String> {
    let file = File::open(path).map_err(|e| format!("打开 {} 失败: {}", path.display(), e))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    const CHUNK_SIZE: usize = 2 * 1024 * 1024;
    const OVERLAP: usize = 128;

    let mut ids = Vec::new();
    let mut secrets = Vec::new();
    let mut buf = vec![0u8; OVERLAP + CHUNK_SIZE];
    let mut carry = 0usize;

    loop {
        let read_n = reader
            .read(&mut buf[carry..carry + CHUNK_SIZE])
            .map_err(|e| format!("读取 {} 失败: {}", path.display(), e))?;
        if read_n == 0 {
            break;
        }
        let valid_len = carry + read_n;
        let window = &buf[..valid_len];

        if collect_ids {
            for id in extract_google_client_ids_from_bytes(window) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        if collect_secrets {
            for secret in extract_google_client_secrets_from_bytes(window) {
                if !secrets.contains(&secret) {
                    secrets.push(secret);
                }
            }
        }

        if valid_len > OVERLAP {
            buf.copy_within(valid_len - OVERLAP..valid_len, 0);
            carry = OVERLAP;
        } else {
            carry = valid_len;
        }
    }

    Ok((ids, secrets))
}

fn locate_official_client_resource_paths() -> Option<(PathBuf, PathBuf)> {
    let exe = crate::modules::process::resolve_antigravity_exe()?;
    let install_dir = exe.parent()?;
    let resources_dir = install_dir.join("resources");
    let asar_path = resources_dir.join("app.asar");
    let ls_path = resources_dir.join("bin").join("language_server.exe");
    Some((asar_path, ls_path))
}

fn discover_oauth_candidates_from_official_client() -> Result<Vec<(String, String)>, String> {
    let Some((asar_path, ls_path)) = locate_official_client_resource_paths() else {
        return Err(
            "未检测到本机已安装的官方 Antigravity 客户端，请先安装官方客户端，或通过环境变量 AGYKIT_OAUTH_CLIENT_ID 与 AGYKIT_OAUTH_CLIENT_SECRET 手动配置"
                .to_string(),
        );
    };

    let asar_fp = file_fingerprint(&asar_path);
    let ls_fp = file_fingerprint(&ls_path);

    if let Ok(guard) = DISCOVERED_OAUTH_CACHE.lock() {
        if let Some(ref cached) = *guard {
            if cached.asar_fp == asar_fp && cached.ls_fp == ls_fp {
                return Ok(build_ordered_candidate_pairs(cached));
            }
        }
    }

    let mut client_ids = Vec::new();
    if asar_fp.is_some() {
        if let Ok(bytes) = std::fs::read(&asar_path) {
            client_ids = extract_personal_client_ids_from_asar_bytes(&bytes);
        }
    }

    let mut client_secrets = Vec::new();
    if ls_fp.is_some() {
        let need_ids_from_ls = client_ids.is_empty();
        let (ls_ids, ls_secrets) = scan_file_for_oauth_tokens(&ls_path, need_ids_from_ls, true)?;
        if client_ids.is_empty() {
            client_ids = ls_ids;
        }
        client_secrets = ls_secrets;
    }

    if client_ids.is_empty() || client_secrets.is_empty() {
        return Err(
            "未能从本机官方 Antigravity 客户端提取到有效的 OAuth 配置，请确认客户端安装完整，或设置环境变量 AGYKIT_OAUTH_CLIENT_ID 与 AGYKIT_OAUTH_CLIENT_SECRET"
                .to_string(),
        );
    }

    crate::modules::logger::log_info(&format!(
        "[OAuth] 已从本机官方 Antigravity 客户端动态读取 OAuth 候选配置 (client_ids={}, secrets={})",
        client_ids.len(),
        client_secrets.len()
    ));

    let entry = DiscoveredOAuthConfig {
        asar_fp,
        ls_fp,
        client_ids,
        client_secrets,
        verified_pair: None,
    };
    let pairs = build_ordered_candidate_pairs(&entry);
    if let Ok(mut guard) = DISCOVERED_OAUTH_CACHE.lock() {
        *guard = Some(entry);
    }
    Ok(pairs)
}

fn build_ordered_candidate_pairs(cfg: &DiscoveredOAuthConfig) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(ref verified) = cfg.verified_pair {
        pairs.push(verified.clone());
    }
    for id in &cfg.client_ids {
        for secret in &cfg.client_secrets {
            let pair = (id.clone(), secret.clone());
            if !pairs.contains(&pair) {
                pairs.push(pair);
            }
        }
    }
    pairs
}

fn remember_verified_oauth_pair(client_id: &str, client_secret: &str) {
    if let Ok(mut guard) = DISCOVERED_OAUTH_CACHE.lock() {
        if let Some(ref mut cached) = *guard {
            cached.verified_pair = Some((client_id.to_string(), client_secret.to_string()));
        }
    }
}

struct ResolvedOAuthCandidates {
    candidates: Vec<(String, String)>,
    client_key: String,
    from_discovery: bool,
}

/// 解析 OAuth 客户端凭据候选对：优先使用显式环境变量，默认运行时从本机官方客户端动态读取
fn resolve_oauth_credential_candidates(
    preferred: Option<&str>,
) -> Result<ResolvedOAuthCandidates, String> {
    let client_key = resolve_oauth_client_key(preferred)?;
    let env_id = read_non_empty_env(ENV_OAUTH_CLIENT_ID);
    let env_secret = read_non_empty_env(ENV_OAUTH_CLIENT_SECRET);
    match (env_id, env_secret) {
        (Some(id), Some(secret)) => Ok(ResolvedOAuthCandidates {
            candidates: vec![(id, secret)],
            client_key,
            from_discovery: false,
        }),
        (Some(_), None) => Err(format!(
            "已设置 {} 但缺少 {}，请补全或同时移除以启用官方客户端自动读取",
            ENV_OAUTH_CLIENT_ID, ENV_OAUTH_CLIENT_SECRET
        )),
        (None, Some(_)) => Err(format!(
            "已设置 {} 但缺少 {}，请补全或同时移除以启用官方客户端自动读取",
            ENV_OAUTH_CLIENT_SECRET, ENV_OAUTH_CLIENT_ID
        )),
        (None, None) => {
            let candidates = discover_oauth_candidates_from_official_client()?;
            Ok(ResolvedOAuthCandidates {
                candidates,
                client_key,
                from_discovery: true,
            })
        }
    }
}

/// 使用 refresh_token 刷新 access_token（仅用于冷号手动单点刷新、导入与切号续期）
pub async fn refresh_access_token(refresh_token: &str) -> Result<TokenResponse, String> {
    refresh_access_token_with_client(refresh_token, None).await
}

/// 使用指定 OAuth client 刷新 access_token。
pub async fn refresh_access_token_with_client(
    refresh_token: &str,
    oauth_client_key: Option<&str>,
) -> Result<TokenResponse, String> {
    let client = crate::utils::http::shared_client();
    refresh_access_token_at(client, TOKEN_URL, refresh_token, oauth_client_key).await
}

async fn refresh_access_token_at(
    client: &reqwest::Client,
    token_url: &str,
    refresh_token: &str,
    oauth_client_key: Option<&str>,
) -> Result<TokenResponse, String> {
    let preferred_owned = oauth_client_key.map(str::to_owned);
    let ResolvedOAuthCandidates {
        candidates,
        client_key,
        from_discovery,
    } = tokio::task::spawn_blocking(move || {
        resolve_oauth_credential_candidates(preferred_owned.as_deref())
    })
    .await
    .map_err(|e| format!("读取 OAuth 配置任务失败: {}", e))??;

    let mut last_client_err: Option<String> = None;

    for (client_id, client_secret) in candidates {
        let params = [
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ];

        for attempt in 0..2 {
            let response = client
                .post(token_url)
                .header(reqwest::header::USER_AGENT, NATIVE_OAUTH_USER_AGENT)
                .form(&params)
                .send()
                .await
                .map_err(|e| format!("刷新请求失败: {}", e))?;

            if response.status().is_success() {
                let mut token_data = response
                    .json::<TokenResponse>()
                    .await
                    .map_err(|e| format!("刷新数据解析失败: {}", e))?;
                token_data.oauth_client_key = Some(client_key);
                if from_discovery {
                    remember_verified_oauth_pair(&client_id, &client_secret);
                }
                return Ok(token_data);
            }

            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                crate::modules::quota::trip_global_rate_limit_breaker("OAuth token 接口返回 429");
                return Err(format!("刷新被限流 (429): {}", error_text));
            }

            let oauth_error = serde_json::from_str::<serde_json::Value>(&error_text)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(|e| e.as_str())
                        .map(str::to_owned)
                });

            // 仅在动态发现多组候选且返回 invalid_client 时继续尝试下一组配对，不误伤 invalid_grant
            if from_discovery && oauth_error.as_deref() == Some("invalid_client") {
                last_client_err = Some(error_text);
                break;
            }

            if attempt == 0 && oauth_error.as_deref() == Some("invalid_grant") {
                crate::modules::logger::log_warn("OAuth invalid_grant，短暂退避后再次确认");
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            return Err(format!("刷新失败: {}", error_text));
        }
    }

    Err(format!(
        "刷新失败（未能匹配官方客户端 OAuth 凭据对）: {}",
        last_client_err.unwrap_or_else(|| "invalid_client".to_string())
    ))
}

/// 获取用户信息（原生面板未提供邮箱时的兜底接口）
pub async fn get_user_info(access_token: &str) -> Result<UserInfo, String> {
    let client = crate::utils::http::shared_client();

    let response = client
        .get(USERINFO_URL)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| format!("用户信息请求失败: {}", e))?;

    if response.status().is_success() {
        response
            .json::<UserInfo>()
            .await
            .map_err(|e| format!("用户信息解析失败: {}", e))
    } else {
        let error_text = response.text().await.unwrap_or_default();
        Err(format!("获取用户信息失败: {}", error_text))
    }
}

/// 检查并在需要时刷新 Token
pub async fn ensure_fresh_token(
    current_token: &crate::models::TokenData,
) -> Result<crate::models::TokenData, String> {
    let now = chrono::Local::now().timestamp();

    if !token_needs_refresh(current_token.expiry_timestamp, now) {
        return Ok(current_token.clone());
    }

    crate::modules::logger::log_info("Token 即将过期，正在刷新...");
    let response = refresh_access_token_with_client(
        &current_token.refresh_token,
        current_token.oauth_client_key.as_deref(),
    )
    .await?;

    Ok(build_refreshed_token(current_token, response))
}

fn build_refreshed_token(
    current_token: &crate::models::TokenData,
    response: TokenResponse,
) -> crate::models::TokenData {
    let mut token = crate::models::TokenData::new(
        response.access_token,
        response
            .refresh_token
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| current_token.refresh_token.clone()),
        response.expires_in,
        current_token.email.clone(),
        current_token.project_id.clone(),
        current_token.session_id.clone(),
    )
    .with_oauth_metadata(
        response.oauth_client_key,
        response.id_token.or_else(|| current_token.id_token.clone()),
    );
    token.is_gcp_tos = current_token.is_gcp_tos;
    token
}

fn token_needs_refresh(expiry_timestamp: i64, now: i64) -> bool {
    expiry_timestamp <= now + TOKEN_REFRESH_SKEW_SECONDS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_client_id(project: &str, tag: &str) -> String {
        let suffix = std::str::from_utf8(GOOGLE_CLIENT_ID_SUFFIX).unwrap();
        format!("{project}-{tag}{suffix}")
    }

    fn fake_client_secret() -> String {
        let prefix = std::str::from_utf8(GOOGLE_CLIENT_SECRET_PREFIX).unwrap();
        format!("{prefix}{}", "a1b2c3d4e5f6g7h8i9j0k1l2m3n4")
    }

    #[test]
    fn extract_personal_client_id_prefers_personal_section_over_business() {
        let biz_id = fake_client_id("999999999999", "business0000000000000000000000");
        let personal_id = fake_client_id("123456789012", "personal0000000000000000000000");
        let fake_asar = format!(
            "const CLIENTS = [{{ // Google Cloud (business) accounts.\n clientId: '{biz_id}', }}, {{ // Personal accounts.\n clientId: '{personal_id}', }}];"
        );
        let ids = extract_personal_client_ids_from_asar_bytes(fake_asar.as_bytes());
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], personal_id);
    }

    #[test]
    fn extract_tokens_from_compact_go_rodata_respects_exact_boundaries() {
        // 模拟 Go .rodata 字符串池无空字符紧密拼接
        let id = fake_client_id("123456789012", "abcdefghijklmnop1234567890abcd");
        let secret = fake_client_secret();
        let compact = format!(
            "runtime.Goexit called{id}[AuthProvider]generateContent{secret}https://cloudcode-pa.googleapis.com"
        );
        let ids = extract_google_client_ids_from_bytes(compact.as_bytes());
        assert_eq!(ids, vec![id]);

        let secrets = extract_google_client_secrets_from_bytes(compact.as_bytes());
        assert_eq!(secrets, vec![secret]);
        assert_eq!(secrets[0].len(), GOOGLE_CLIENT_SECRET_LEN);
    }

    #[test]
    fn ordered_candidate_pairs_puts_verified_pair_first_without_duplicates() {
        let cfg = DiscoveredOAuthConfig {
            asar_fp: None,
            ls_fp: None,
            client_ids: vec!["id1".into(), "id2".into()],
            client_secrets: vec!["sec1".into(), "sec2".into()],
            verified_pair: Some(("id2".into(), "sec2".into())),
        };
        let pairs = build_ordered_candidate_pairs(&cfg);
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[0], ("id2".to_string(), "sec2".to_string()));
    }
}
