//! 模型请求的出口配置：显式代理、代理例外与自定义根证书。
//!
//! 对应原 `adapters/src/network/{http-config,proxy-fetch,subprocess-env}.ts`。模型和 MCP 请求
//! 只认这里的配置，不读 shell 的代理变量：那些变量只给工具子进程和 WebFetch，
//! 见 [`http_client_builder`]、[`web_client_builder`]、[`subprocess_env`]。

use std::collections::BTreeMap;
use std::path::PathBuf;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Url;

use crate::error::ProviderError;

pub const NOCODE_HTTP_PROXY_ENV_KEY: &str = "NOCODE_HTTP_PROXY";
pub const NOCODE_NO_PROXY_ENV_KEY: &str = "NOCODE_NO_PROXY";
pub const NOCODE_AGENT_CA_CERT_ENV_KEY: &str = "NOCODE_AGENT_CA_CERT";

const PROXY_ENV_KEYS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];
const NO_PROXY_ENV_KEYS: [&str; 2] = ["NO_PROXY", "no_proxy"];
const CA_ENV_KEYS: [&str; 5] = [
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];

/// 对应原配置 `network.{httpProxy,noProxy,caCertFile}`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkConfig {
    pub http_proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub ca_cert_file: Option<PathBuf>,
}

fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl NetworkConfig {
    /// 显式配置优先，其次 `NOCODE_*` 环境变量。
    pub fn resolve(configured: &NetworkConfig) -> Self {
        Self::resolve_with(configured, |key| std::env::var(key).ok())
    }

    pub fn resolve_with(
        configured: &NetworkConfig,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Self {
        Self {
            http_proxy: non_blank(configured.http_proxy.clone())
                .or_else(|| non_blank(lookup(NOCODE_HTTP_PROXY_ENV_KEY))),
            no_proxy: non_blank(configured.no_proxy.clone())
                .or_else(|| non_blank(lookup(NOCODE_NO_PROXY_ENV_KEY))),
            ca_cert_file: configured
                .ca_cert_file
                .clone()
                .filter(|path| !path.as_os_str().is_empty())
                .or_else(|| non_blank(lookup(NOCODE_AGENT_CA_CERT_ENV_KEY)).map(PathBuf::from)),
        }
    }
}

/// 没写协议时按 http；空值返回 None。
fn with_proxy_scheme(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_scheme = trimmed.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    Some(if has_scheme {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    })
}

/// 格式不对返回 None。
fn normalize_proxy_url(value: &str) -> Option<Url> {
    Url::parse(&with_proxy_scheme(value)?).ok()
}

/// 设置页保存前的检查：能当代理地址用（没写协议按 http）。
pub fn is_valid_proxy(value: &str) -> bool {
    normalize_proxy_url(value)
        .is_some_and(|url| url.host_str().is_some_and(|host| !host.is_empty()))
}

/// 配置转成子进程环境，盖过继承来的值。对应原 `applyNetworkEgressEnv`。
pub fn subprocess_env(network: &NetworkConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let mut fill = |keys: &[&str], value: Option<String>| {
        if let Some(value) = value {
            for key in keys {
                env.insert((*key).to_string(), value.clone());
            }
        }
    };
    fill(
        &PROXY_ENV_KEYS,
        network.http_proxy.as_deref().and_then(with_proxy_scheme),
    );
    fill(&NO_PROXY_ENV_KEYS, network.no_proxy.clone());
    fill(
        &CA_ENV_KEYS,
        network
            .ca_cert_file
            .as_ref()
            .map(|path| path.display().to_string()),
    );
    env
}

fn normalize_no_proxy_host(value: &str) -> String {
    let host = value.trim();
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.strip_suffix('.').unwrap_or(host).to_lowercase()
}

/// 例外条目 → (host, port)。支持 `host`、`host:port`、`[v6]`、URL 与 `*`。
fn parse_no_proxy_token(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim().to_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "*" {
        return Some(("*".to_string(), None));
    }
    if trimmed.contains("://") {
        let parsed = Url::parse(&trimmed).ok()?;
        return Some((
            normalize_no_proxy_host(parsed.host_str().unwrap_or_default()),
            parsed.port().map(|port| port.to_string()),
        ));
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            if end > 0 {
                return Some((normalize_no_proxy_host(&rest[..end]), None));
            }
        }
    }
    // 只有一个冒号才算 host:port，否则是裸 IPv6
    match trimmed.rfind(':') {
        Some(position) if position > 0 && trimmed.find(':') == Some(position) => Some((
            normalize_no_proxy_host(&trimmed[..position]),
            Some(trimmed[position + 1..].to_string()),
        )),
        _ => Some((normalize_no_proxy_host(&trimmed), None)),
    }
}

fn matches_no_proxy_host(host: &str, pattern: &str) -> bool {
    let suffix = pattern
        .strip_prefix("*.")
        .or_else(|| pattern.strip_prefix('.'));
    if let Some(suffix) = suffix {
        return host == suffix || host.ends_with(&format!(".{suffix}"));
    }
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

/// 这个地址要不要绕过代理。
pub fn should_bypass_proxy(url: &Url, no_proxy: Option<&str>) -> bool {
    let host = normalize_no_proxy_host(url.host_str().unwrap_or_default());
    let (false, Some(no_proxy)) = (host.is_empty(), no_proxy) else {
        return false;
    };
    let port = url.port_or_known_default().map(|port| port.to_string());
    no_proxy
        .split(',')
        .filter_map(parse_no_proxy_token)
        .any(|(pattern, token_port)| {
            if pattern == "*" {
                return true;
            }
            if token_port.is_some() && token_port != port {
                return false;
            }
            matches_no_proxy_host(&host, &pattern)
        })
}

/// 按配置装好代理和根证书的 builder。代理地址或证书不可用时返回错误：静默忽略会让
/// 本该走代理的请求直连出去。
pub fn http_client_builder(network: &NetworkConfig) -> Result<reqwest::ClientBuilder, String> {
    apply_network(reqwest::Client::builder().no_proxy(), network)
}

/// WebFetch 替用户访问网页：没有显式代理时沿用环境里的代理变量。
pub fn web_client_builder(network: &NetworkConfig) -> Result<reqwest::ClientBuilder, String> {
    apply_network(reqwest::Client::builder(), network)
}

fn apply_network(
    mut builder: reqwest::ClientBuilder,
    network: &NetworkConfig,
) -> Result<reqwest::ClientBuilder, String> {
    if let Some(proxy) = network.http_proxy.as_deref() {
        let proxy_url = normalize_proxy_url(proxy)
            .ok_or_else(|| format!("Invalid network.httpProxy: {proxy}"))?;
        if !matches!(proxy_url.scheme(), "http" | "https") {
            return Err(format!("Unsupported proxy scheme: {}", proxy_url.scheme()));
        }
        let no_proxy = network.no_proxy.clone();
        builder = builder.proxy(reqwest::Proxy::custom(move |url| {
            (!should_bypass_proxy(url, no_proxy.as_deref())).then(|| proxy_url.clone())
        }));
    }
    if let Some(path) = network.ca_cert_file.as_deref() {
        let pem = std::fs::read(path)
            .map_err(|e| format!("Failed to read CA certificates {}: {e}", path.display()))?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem)
            .map_err(|e| format!("Invalid CA certificates {}: {e}", path.display()))?;
        if certificates.is_empty() {
            return Err(format!("No CA certificates in {}", path.display()));
        }
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    Ok(builder)
}

/// 配好的 HTTP 客户端。配置错误推迟到发请求时报，构造 provider 本身不失败。
#[derive(Clone)]
pub(crate) struct ProviderHttp {
    client: reqwest::Client,
    error: Option<String>,
}

impl ProviderHttp {
    pub fn new(headers: &BTreeMap<String, String>, network: &NetworkConfig) -> Self {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            if let (Ok(name), Ok(value)) = (
                HeaderName::try_from(name.as_str()),
                HeaderValue::try_from(value.as_str()),
            ) {
                map.insert(name, value);
            }
        }
        let built = http_client_builder(network).and_then(|builder| {
            builder
                .default_headers(map)
                .build()
                .map_err(|e| e.to_string())
        });
        match built {
            Ok(client) => Self {
                client,
                error: None,
            },
            Err(error) => Self {
                client: reqwest::Client::new(),
                error: Some(error),
            },
        }
    }

    pub fn client(&self) -> Result<&reqwest::Client, ProviderError> {
        match &self.error {
            Some(error) => Err(ProviderError::InvalidOption(error.clone())),
            None => Ok(&self.client),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 36500
    const TEST_CA: &str = "-----BEGIN CERTIFICATE-----
MIIBYjCCAQigAwIBAgIUaMsJ4QpXgA5lQxb577GZ1s7B4RkwCgYIKoZIzj0EAwIw
FjEUMBIGA1UEAwwLemNvZGUgdGVzdHMwIBcNMjYxMTAyMDgyNTAzWhgPMjEyNjEw
MDkwODI1MDNaMBYxFDASBgNVBAMMC3pjb2RlIHRlc3RzMFkwEwYHKoZIzj0CAQYI
KoZIzj0DAQcDQgAEpHw8RsstDOTL92IaljPBKFzKMRCI5WskPu2BZjb4seAd7+d+
ljVfUnXNm2Wpg9bt2ZtNlsKafwno27Ge1LORqqMyMDAwHQYDVR0OBBYEFOp5eCXc
/aU8ZJJjBHWhnmY43WvOMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAw
RQIhAPrZBAVWj/P513xz7+z3Vjgz523yR8ru5kGA0bvcjtdIAiBSK6r/6CmAVLKO
fd3/iKSqNiowwm2nSs62agoE7ScD8A==
-----END CERTIFICATE-----
";

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn lookup(key: &str) -> Option<String> {
        match key {
            NOCODE_HTTP_PROXY_ENV_KEY => Some(" http://env:1 ".into()),
            NOCODE_NO_PROXY_ENV_KEY => Some("env.local".into()),
            NOCODE_AGENT_CA_CERT_ENV_KEY => Some("/env/ca.pem".into()),
            _ => None,
        }
    }

    #[test]
    fn explicit_values_win_over_the_environment() {
        let empty = NetworkConfig::resolve_with(&NetworkConfig::default(), lookup);
        assert_eq!(empty.http_proxy.as_deref(), Some("http://env:1"));
        assert_eq!(empty.no_proxy.as_deref(), Some("env.local"));
        assert_eq!(empty.ca_cert_file, Some(PathBuf::from("/env/ca.pem")));

        let configured = NetworkConfig {
            http_proxy: Some("proxy:8080".into()),
            no_proxy: Some("  ".into()),
            ca_cert_file: Some(PathBuf::from("/mine.pem")),
        };
        let resolved = NetworkConfig::resolve_with(&configured, lookup);
        assert_eq!(resolved.http_proxy.as_deref(), Some("proxy:8080"));
        assert_eq!(resolved.no_proxy.as_deref(), Some("env.local"));
        assert_eq!(resolved.ca_cert_file, Some(PathBuf::from("/mine.pem")));
    }

    #[test]
    fn proxy_urls_default_to_http() {
        assert_eq!(
            normalize_proxy_url("proxy:8080").unwrap().as_str(),
            "http://proxy:8080/"
        );
        assert_eq!(normalize_proxy_url("https://p/").unwrap().scheme(), "https");
        assert_eq!(
            normalize_proxy_url("socks5://p:1").unwrap().scheme(),
            "socks5"
        );
        assert!(normalize_proxy_url("  ").is_none());
    }

    #[test]
    fn proxy_validation_needs_a_host() {
        assert!(is_valid_proxy("127.0.0.1:7890"));
        assert!(is_valid_proxy("http://proxy.corp:3128"));
        assert!(!is_valid_proxy("http://"));
        assert!(!is_valid_proxy("not a url"));
        assert!(!is_valid_proxy(""));
    }

    #[test]
    fn no_proxy_matches_hosts_suffixes_and_ports() {
        let bypass = |target: &str, rule: &str| should_bypass_proxy(&url(target), Some(rule));
        assert!(bypass("https://api.example.com/v1", "example.com"));
        assert!(bypass("https://example.com", "*.example.com"));
        assert!(bypass("https://a.example.com", ".example.com"));
        assert!(!bypass("https://notexample.com", "example.com"));
        assert!(bypass("https://anything.test", "a.b, *"));
        assert!(bypass("http://localhost:3000", "localhost:3000"));
        assert!(!bypass("http://localhost:3001", "localhost:3000"));
        assert!(bypass("https://host.example", "host.example:443"));
        assert!(!bypass("http://host.example", "host.example:443"));
        assert!(bypass("http://[::1]:8080/", "[::1]"));
        assert!(bypass("http://[::1]:8080/", "::1"));
        assert!(bypass("https://svc.internal/", "https://svc.internal"));
        assert!(bypass("https://EXAMPLE.com./", "example.COM"));
        assert!(!should_bypass_proxy(&url("https://a.b"), None));
        assert!(!bypass("https://a.b", " , "));
    }

    #[test]
    fn broken_configuration_fails_at_request_time() {
        let failing = |network: NetworkConfig| {
            let http = ProviderHttp::new(&BTreeMap::new(), &network);
            http.client().err().map(|error| error.to_string())
        };
        assert!(failing(NetworkConfig::default()).is_none());

        let socks = NetworkConfig {
            http_proxy: Some("socks5://127.0.0.1:1".into()),
            ..Default::default()
        };
        assert!(failing(socks)
            .unwrap()
            .contains("Unsupported proxy scheme: socks5"));

        let bad = NetworkConfig {
            http_proxy: Some("http://[".into()),
            ..Default::default()
        };
        assert!(failing(bad).unwrap().contains("Invalid network.httpProxy"));

        let dir = tempfile::tempdir().unwrap();
        let missing = NetworkConfig {
            ca_cert_file: Some(dir.path().join("missing.pem")),
            ..Default::default()
        };
        assert!(failing(missing)
            .unwrap()
            .contains("Failed to read CA certificates"));

        let garbage = dir.path().join("garbage.pem");
        std::fs::write(&garbage, "not a certificate").unwrap();
        let garbage = NetworkConfig {
            ca_cert_file: Some(garbage),
            ..Default::default()
        };
        assert!(failing(garbage).unwrap().contains("CA certificates"));
    }

    #[test]
    fn a_pem_bundle_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, TEST_CA).unwrap();
        let network = NetworkConfig {
            ca_cert_file: Some(path),
            ..Default::default()
        };
        assert!(ProviderHttp::new(&BTreeMap::new(), &network)
            .client()
            .is_ok());
    }

    #[test]
    fn subprocess_env_covers_every_variable_and_skips_what_is_unset() {
        let env = subprocess_env(&NetworkConfig {
            http_proxy: Some("p:8080".into()),
            no_proxy: None,
            ca_cert_file: Some("/ca.pem".into()),
        });
        assert_eq!(env["HTTPS_PROXY"], "http://p:8080");
        assert_eq!(env["all_proxy"], "http://p:8080");
        assert_eq!(env["GIT_SSL_CAINFO"], "/ca.pem");
        assert!(!env.contains_key("NO_PROXY"));
        assert!(subprocess_env(&NetworkConfig::default()).is_empty());
    }

    /// 由 [`shell_proxy_variables_do_not_reach_model_requests`] 在子进程里运行。
    #[tokio::test]
    #[ignore = "needs HTTP_PROXY set by its parent test"]
    async fn connects_directly_despite_the_shell_proxy() {
        let (port, server) = fake_proxy().await;
        let client = http_client_builder(&NetworkConfig::default())
            .unwrap()
            .build()
            .unwrap();
        let response = client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(server.await.unwrap(), "GET / HTTP/1.1");
    }

    // 改环境变量会影响同进程的其它测试，放到子进程里
    #[test]
    fn shell_proxy_variables_do_not_reach_model_requests() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "network::tests::connects_directly_despite_the_shell_proxy",
            ])
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("http_proxy", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// 单连接的假代理：记下请求行，回一个最小响应。
    async fn fake_proxy() -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap_or(0);
            let reply = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            let _ = socket.write_all(reply.as_bytes()).await;
            String::from_utf8_lossy(&buffer[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        });
        (port, task)
    }

    #[tokio::test]
    async fn requests_go_through_the_explicit_proxy() {
        let (port, proxy) = fake_proxy().await;
        let network = NetworkConfig {
            http_proxy: Some(format!("127.0.0.1:{port}")),
            no_proxy: Some("elsewhere.test".into()),
            ca_cert_file: None,
        };
        let http = ProviderHttp::new(&BTreeMap::new(), &network);
        let response = http
            .client()
            .unwrap()
            .get("http://model.test/v1/ping")
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(
            proxy.await.unwrap(),
            "GET http://model.test/v1/ping HTTP/1.1"
        );
    }

    #[tokio::test]
    async fn no_proxy_targets_connect_directly() {
        let (port, server) = fake_proxy().await;
        // 代理端口没有人监听：走了代理就会连接失败
        let network = NetworkConfig {
            http_proxy: Some("http://127.0.0.1:9".into()),
            no_proxy: Some("127.0.0.1".into()),
            ca_cert_file: None,
        };
        let http = ProviderHttp::new(&BTreeMap::new(), &network);
        let target = format!("http://127.0.0.1:{port}/direct");
        let response = http.client().unwrap().get(&target).send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(server.await.unwrap(), "GET /direct HTTP/1.1");
    }
}
