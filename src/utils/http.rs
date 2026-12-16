use reqwest::Client;
use std::sync::OnceLock;
use std::time::Duration;

static SHARED_CLIENT: OnceLock<Client> = OnceLock::new();
static LOOPBACK_CLIENT: OnceLock<Client> = OnceLock::new();

pub(crate) fn shared_client() -> &'static Client {
    SHARED_CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .expect("初始化共享 HTTP 客户端失败")
    })
}

/// 供本机 LanguageServer 回环查询复用：强制 no_proxy 避免系统代理劫持 127.0.0.1 请求
pub(crate) fn loopback_client() -> &'static Client {
    LOOPBACK_CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(2))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(30))
            .no_proxy()
            .build()
            .expect("初始化本机回环 HTTP 客户端失败")
    })
}
