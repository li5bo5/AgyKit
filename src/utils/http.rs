use reqwest::Client;
use std::sync::OnceLock;
use std::time::Duration;

static SHARED_CLIENT: OnceLock<Client> = OnceLock::new();
static LOOPBACK_CLIENT: OnceLock<Client> = OnceLock::new();

/// 获取复用的全局 HTTP 客户端（自动遵循系统网络/代理环境，默认 30 秒超时）
pub fn shared_client() -> &'static Client {
    SHARED_CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}

/// 获取复用的本地回环 HTTP 客户端（强制禁用代理，2 秒超时，供 2B 本机 LanguageServer 只读查询复用）
pub fn loopback_client() -> &'static Client {
    LOOPBACK_CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}
