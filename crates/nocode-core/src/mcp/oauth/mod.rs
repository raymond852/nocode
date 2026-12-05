//! 第三方 MCP OAuth（不是账号登录）。
//!
//! 和原版一样分两段：
//! - 运行期（[`request_auth`]）：每个请求读一次 token，临期时在跨进程锁内刷新。被动连接不开
//!   端口、不做 discovery、不注册 client。
//! - 交互授权（[`McpOAuthRuntime::authorize`]）：401 且刷新救不回来时才走，独立事务，成功后
//!   连接层重新握手。授权地址只经状态暴露，不自动拉起浏览器。

mod callback;
mod credentials;
mod flow;
mod interactive;
mod refresh;
mod store;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use nocode_providers::config::{McpOauthConfig, McpServerEntry};
use regex::Regex;
use reqwest::{Client, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use self::credentials::{load_pair, scope_union};
use self::flow::{client_credentials_token, discover_server_info, select_resource, TokenTarget};
use self::interactive::{Outcome, Transaction, TRANSACTION_TTL};
use self::refresh::{refresh_under_lock, RefreshError, RefreshInput};
pub use self::store::CredentialStore;
use self::store::{now_ms, to_hex};
use super::http::{http_client, HttpAuth};
use super::McpError;
use crate::config::NetworkConfig;

/// authorization_code 的配置；没写 `oauth` 字段时全部为空，由服务器的 401 触发。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub client_name: Option<String>,
    pub redirect_path: Option<String>,
    pub scope: Option<String>,
}

enum ServerAuth {
    Code(CodeConfig),
    ClientCredentials {
        client_id: String,
        client_secret: String,
        scope: Option<String>,
    },
    /// 配置了静态 Authorization 头，不走 OAuth。
    Header,
}

fn server_auth(entry: &McpServerEntry) -> ServerAuth {
    match &entry.oauth {
        Some(McpOauthConfig::AuthorizationCode {
            client_id,
            client_secret,
            client_name,
            redirect_path,
            scope,
        }) => ServerAuth::Code(CodeConfig {
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
            client_name: client_name.clone(),
            redirect_path: redirect_path.clone(),
            scope: scope.clone(),
        }),
        Some(McpOauthConfig::ClientCredentials {
            client_id,
            client_secret,
            scope,
            ..
        }) => ServerAuth::ClientCredentials {
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
            scope: scope.clone(),
        },
        None if entry
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization")) =>
        {
            ServerAuth::Header
        }
        // 新建的 HTTP MCP 常只写 URL：OAuth 由服务端触发，不要求预先配置
        None => ServerAuth::Code(CodeConfig::default()),
    }
}

/// token 和动态 client 都绑定授权语义：scope、client、回调路径变了就要重新授权。
fn credential_key_prefix(server: &str, url: &str, config: &CodeConfig) -> String {
    let fields = [
        server,
        url,
        config.client_id.as_deref().unwrap_or(""),
        config.scope.as_deref().unwrap_or(""),
        config.redirect_path.as_deref().unwrap_or(""),
    ];
    let digest = Sha256::digest(fields.join("\n").as_bytes());
    format!("mcp:oauth:{}", &to_hex(&digest)[..24])
}

fn encode_uri_component(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn normalize_callback_path(value: Option<&str>, server: &str) -> String {
    match value.filter(|path| !path.is_empty()) {
        None => format!("/oauth/callback/mcp/{}", encode_uri_component(server)),
        Some(path) if path.starts_with('/') => path.to_string(),
        Some(path) => format!("/{path}"),
    }
}

/// `WWW-Authenticate` 里的线索。
#[derive(Debug, Default, PartialEq, Eq)]
struct Challenge {
    resource_metadata_url: Option<String>,
    scope: Option<String>,
    error: Option<String>,
}

fn challenge_field(header: &str, name: &str) -> Option<String> {
    static FIELDS: OnceLock<Regex> = OnceLock::new();
    let fields = FIELDS.get_or_init(|| {
        Regex::new(r#"(?:^|[\s,])([A-Za-z_]+)=(?:"([^"]+)"|([^\s,]+))"#).expect("固定的正则")
    });
    fields
        .captures_iter(header)
        .find(|fields| &fields[1] == name)
        .and_then(|fields| fields.get(2).or(fields.get(3)))
        .map(|value| value.as_str().to_string())
}

fn parse_challenge(header: Option<&str>) -> Challenge {
    let Some(header) = header else {
        return Challenge::default();
    };
    let mut words = header.split_whitespace();
    let is_bearer = words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("bearer"));
    if !is_bearer || words.next().is_none() {
        return Challenge::default();
    }
    Challenge {
        resource_metadata_url: challenge_field(header, "resource_metadata")
            .filter(|url| Url::parse(url).is_ok()),
        scope: challenge_field(header, "scope"),
        error: challenge_field(header, "error"),
    }
}

pub struct McpOAuthRuntime {
    store: CredentialStore,
    transaction_ttl: Duration,
}

impl McpOAuthRuntime {
    /// 用用户级共享凭据文件。
    pub fn for_user() -> Self {
        Self::with_store(CredentialStore::for_user())
    }

    pub fn with_store(store: CredentialStore) -> Self {
        Self {
            store,
            transaction_ttl: TRANSACTION_TTL,
        }
    }

    #[cfg(test)]
    fn with_transaction_ttl(mut self, ttl: Duration) -> Self {
        self.transaction_ttl = ttl;
        self
    }

    /// 交互授权。连接层在 401 后调用；`on_pending` 收到授权地址，返回前授权已完成或已失败。
    pub async fn authorize(
        &self,
        server: &str,
        entry: &McpServerEntry,
        network: &NetworkConfig,
        www_authenticate: Option<&str>,
        on_pending: &(dyn Fn(String) + Send + Sync),
    ) -> Result<(), McpError> {
        let (ServerAuth::Code(config), Some(url)) = (server_auth(entry), entry.url.as_deref())
        else {
            return Err(McpError::Authorization(format!(
                "MCP server {server} is not configured for OAuth authorization"
            )));
        };
        let key_prefix = credential_key_prefix(server, url, &config);
        let challenge = parse_challenge(www_authenticate);
        // step-up 的最终 scope 是 配置 ∪ 已授予 ∪ 服务器要求：只带新 scope 重新授权时，授权
        // 服务器可能收回之前给的，下一个请求又 403
        let requested_scope = match challenge.error.as_deref() {
            Some("insufficient_scope") if challenge.scope.is_some() => {
                let granted = load_pair(&self.store, &key_prefix)?
                    .and_then(|pair| pair.tokens)
                    .and_then(|tokens| {
                        tokens
                            .get("scope")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                scope_union(&[
                    config.scope.as_deref(),
                    granted.as_deref(),
                    challenge.scope.as_deref(),
                ])
            }
            _ => config.scope.clone(),
        };
        let transaction = Transaction {
            store: &self.store,
            http: http_client(network)?,
            server,
            server_url: url,
            config: &config,
            key_prefix: &key_prefix,
            requested_scope,
            resource_metadata_url: challenge.resource_metadata_url,
            ttl: self.transaction_ttl,
            notify: on_pending,
        };
        match interactive::run(&transaction).await.map_err(McpError::Authorization)? {
            Outcome::Authorized | Outcome::AlreadyAuthorized => Ok(()),
            Outcome::Pending => Err(McpError::Authorization(format!(
                "MCP server {server} OAuth authorization is still in progress; complete it in the browser and reconnect"
            ))),
            Outcome::Failed(message) => Err(McpError::Authorization(message)),
        }
    }
}

/// 这个 server 能否走交互授权。
pub fn runtime_for<'a>(
    entry: &McpServerEntry,
    runtime: Option<&'a Arc<McpOAuthRuntime>>,
) -> Option<&'a Arc<McpOAuthRuntime>> {
    match server_auth(entry) {
        ServerAuth::Code(_) if entry.url.is_some() => runtime,
        _ => None,
    }
}

/// 运行期凭据；stdio、静态请求头或没有运行时时返回 `None`。
pub fn request_auth(
    server: &str,
    entry: &McpServerEntry,
    runtime: Option<&Arc<McpOAuthRuntime>>,
    network: &NetworkConfig,
) -> Option<Arc<dyn HttpAuth>> {
    let runtime = runtime?;
    let url = entry.url.as_deref()?;
    match server_auth(entry) {
        ServerAuth::Code(config) => Some(Arc::new(TokenAuth {
            runtime: runtime.clone(),
            network: network.clone(),
            key_prefix: credential_key_prefix(server, url, &config),
            server: server.to_string(),
            server_url: url.to_string(),
            static_client_id: config.client_id,
        })),
        ServerAuth::ClientCredentials {
            client_id,
            client_secret,
            scope,
        } => Some(Arc::new(ClientCredentialsAuth {
            network: network.clone(),
            client: json!({"client_id": client_id, "client_secret": client_secret}),
            scope,
            server: server.to_string(),
            server_url: url.to_string(),
            token: tokio::sync::Mutex::new(None),
        })),
        ServerAuth::Header => None,
    }
}

/// authorization_code 的运行期凭据：只读 token 和刷新，401 时交回连接层。
struct TokenAuth {
    runtime: Arc<McpOAuthRuntime>,
    network: NetworkConfig,
    key_prefix: String,
    server: String,
    server_url: String,
    static_client_id: Option<String>,
}

impl TokenAuth {
    async fn refresh(&self, reactive: bool) -> Result<String, RefreshError> {
        let http: Client =
            http_client(&self.network).map_err(|e| RefreshError::Fatal(e.to_string()))?;
        refresh_under_lock(&RefreshInput {
            store: &self.runtime.store,
            http: &http,
            key_prefix: &self.key_prefix,
            server: &self.server,
            server_url: &self.server_url,
            static_client_id: self.static_client_id.as_deref(),
            reactive,
        })
        .await
    }

    fn temporary(&self) -> McpError {
        McpError::Authorization(format!(
            "MCP server {} OAuth token refresh failed temporarily",
            self.server
        ))
    }
}

#[async_trait::async_trait]
impl HttpAuth for TokenAuth {
    async fn bearer_token(&self) -> Result<Option<String>, McpError> {
        // 没有 token 时照发请求：拿到 401 再统一分类
        let Some(pair) = load_pair(&self.runtime.store, &self.key_prefix)? else {
            return Ok(None);
        };
        let Some(access) = pair.access_token() else {
            return Ok(None);
        };
        if !pair.near_expiry(now_ms()) || pair.refresh_token().is_none() {
            return Ok(Some(access.to_string()));
        }
        match self.refresh(false).await {
            Ok(token) => Ok(Some(token)),
            Err(RefreshError::Interactive(reason)) => Err(McpError::Unauthorized {
                message: format!(
                    "MCP server {} requires interactive OAuth authorization ({reason})",
                    self.server
                ),
                www_authenticate: None,
            }),
            Err(RefreshError::Temporary) => Err(self.temporary()),
            Err(RefreshError::Fatal(message)) => Err(McpError::Authorization(message)),
        }
    }

    async fn on_unauthorized(&self, _challenge: Option<&str>) -> Result<bool, McpError> {
        let pair = load_pair(&self.runtime.store, &self.key_prefix)?;
        if pair.is_none_or(|pair| pair.refresh_token().is_none()) {
            return Ok(false);
        }
        match self.refresh(true).await {
            Ok(_) => Ok(true),
            Err(RefreshError::Interactive(_)) => Ok(false),
            Err(RefreshError::Temporary) => Err(self.temporary()),
            Err(RefreshError::Fatal(message)) => Err(McpError::Authorization(message)),
        }
    }
}

/// client_credentials：token 只在内存，401 时取新的（和原版用的 SDK provider 一样）。
struct ClientCredentialsAuth {
    network: NetworkConfig,
    client: Value,
    scope: Option<String>,
    server: String,
    server_url: String,
    token: tokio::sync::Mutex<Option<String>>,
}

impl ClientCredentialsAuth {
    async fn fetch_token(&self, challenge: &Challenge) -> Result<String, String> {
        let http = http_client(&self.network).map_err(|e| e.to_string())?;
        let server_url = Url::parse(&self.server_url).map_err(|e| e.to_string())?;
        let discovery = discover_server_info(
            &http,
            &server_url,
            challenge.resource_metadata_url.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let resource = select_resource(&server_url, discovery.resource_metadata.as_ref())
            .map_err(|e| e.to_string())?;
        // scope：服务器要求 → 资源声明 → 配置
        let supported = discovery
            .resource_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("scopes_supported"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|scopes| !scopes.is_empty());
        let scope = challenge
            .scope
            .clone()
            .or(supported)
            .or_else(|| self.scope.clone());
        let target = TokenTarget {
            authorization_server: &discovery.authorization_server_url,
            metadata: discovery.authorization_server_metadata.as_ref(),
            client_information: &self.client,
            resource: resource.as_ref(),
        };
        let tokens = client_credentials_token(&http, &target, scope.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        let access = tokens
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(access.to_string())
    }
}

#[async_trait::async_trait]
impl HttpAuth for ClientCredentialsAuth {
    async fn bearer_token(&self) -> Result<Option<String>, McpError> {
        Ok(self.token.lock().await.clone())
    }

    async fn on_unauthorized(&self, challenge: Option<&str>) -> Result<bool, McpError> {
        let challenge = parse_challenge(challenge);
        let mut token = self.token.lock().await;
        let fresh = self.fetch_token(&challenge).await.map_err(|message| {
            McpError::Authorization(format!(
                "MCP server {} OAuth failed: {message}",
                self.server
            ))
        })?;
        *token = Some(fresh);
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
