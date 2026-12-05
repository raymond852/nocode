//! OAuth 协议步骤：发现、动态注册、授权地址、换 token。
//!
//! 原版用 `@modelcontextprotocol/client` 的 `auth()` 驱动，这里按同样的顺序实现
//! （RFC 9728、RFC 8414、OIDC Discovery、RFC 7591、PKCE、RFC 8707）。

use std::fmt;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::super::client::LATEST_PROTOCOL_VERSION;
use super::store::{base64url, random_bytes};

const PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";
/// 刷新锁的 45 秒等待预算要盖住一次 discovery 加一次 token 请求。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CODE_RESPONSE_TYPE: &str = "code";
const CODE_CHALLENGE_METHOD: &str = "S256";
const PROTECTED_RESOURCE: &str = "oauth-protected-resource";

/// 授权服务器的结构化错误和其余失败要分开：刷新时只有前者能判定 grant 失效。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowError {
    OAuth { code: String, description: String },
    Other(String),
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OAuth { code, description } if description.is_empty() => f.write_str(code),
            Self::OAuth { description, .. } => f.write_str(description),
            Self::Other(message) => f.write_str(message),
        }
    }
}

fn other(error: impl fmt::Display) -> FlowError {
    FlowError::Other(error.to_string())
}

/// 元数据、动态注册和 token 响应的上限，正常都在几 KiB 以内。对端是不可信的
/// MCP 服务器或它指定的授权服务器；reqwest 开了 gzip，不限长时一个很小的压缩
/// 响应就能在内存里解压出几百 MiB。
const MAX_OAUTH_BODY: usize = 1024 * 1024;

async fn read_json(response: Response) -> Result<Value, FlowError> {
    let (bytes, over) = nocode_providers::sse::read_body_capped(response, MAX_OAUTH_BODY)
        .await
        .map_err(other)?;
    if over {
        return Err(other("OAuth response body exceeds size limit"));
    }
    serde_json::from_slice(&bytes).map_err(other)
}

/// 发现结果。序列化形状就是原版的 `discovery_state` 记录。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryState {
    pub authorization_server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_metadata_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_server_metadata: Option<Value>,
}

/// 授权地址最终会交给用户的浏览器：只接受 http(s)，挡掉 `javascript:` 这类 scheme。
fn http_url(value: &str, field: &str) -> Result<Url, FlowError> {
    let url = Url::parse(value).map_err(|_| other(format!("Invalid {field}: {value}")))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        _ => Err(other(format!("Invalid {field}: {value}"))),
    }
}

fn endpoint_at(authorization_server: &str, path: &str) -> Result<Url, FlowError> {
    let mut url = http_url(authorization_server, "authorization server")?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn str_list<'a>(value: Option<&'a Value>) -> Vec<&'a str> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

async fn get_metadata(client: &Client, url: &Url) -> Option<Response> {
    client
        .get(url.clone())
        .header(PROTOCOL_VERSION_HEADER, LATEST_PROTOCOL_VERSION)
        .header(ACCEPT, "application/json")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()
}

fn well_known_path(kind: &str, pathname: &str) -> String {
    let pathname = pathname.strip_suffix('/').unwrap_or(pathname);
    format!("/.well-known/{kind}{pathname}")
}

async fn protected_resource_response(
    client: &Client,
    server_url: &Url,
    metadata_url: Option<&str>,
) -> Result<Option<Response>, FlowError> {
    if let Some(metadata_url) = metadata_url {
        let url = http_url(metadata_url, "resource metadata url")?;
        return Ok(get_metadata(client, &url).await);
    }
    // 先按路径找，4xx 且不在根路径时退回根
    let mut url = server_url.clone();
    url.set_path(&well_known_path(PROTECTED_RESOURCE, server_url.path()));
    url.set_fragment(None);
    let response = get_metadata(client, &url).await;
    let fall_back = server_url.path() != "/"
        && response
            .as_ref()
            .is_none_or(|response| response.status().is_client_error());
    if !fall_back {
        return Ok(response);
    }
    let mut root = url;
    root.set_path(&format!("/.well-known/{PROTECTED_RESOURCE}"));
    root.set_query(None);
    Ok(get_metadata(client, &root).await)
}

pub async fn discover_protected_resource(
    client: &Client,
    server_url: &Url,
    metadata_url: Option<&str>,
) -> Result<Value, FlowError> {
    let response = protected_resource_response(client, server_url, metadata_url).await?;
    let Some(response) = response.filter(|response| response.status() != StatusCode::NOT_FOUND)
    else {
        return Err(other(
            "Resource server does not implement OAuth 2.0 Protected Resource Metadata.",
        ));
    };
    if !response.status().is_success() {
        return Err(other(format!(
            "HTTP {} trying to load well-known OAuth protected resource metadata.",
            response.status().as_u16()
        )));
    }
    let metadata = read_json(response).await?;
    if metadata.get("resource").and_then(Value::as_str).is_none() {
        return Err(other("Invalid OAuth protected resource metadata."));
    }
    Ok(metadata)
}

/// 待试地址和类型（`true` 为 OAuth，`false` 为 OIDC）。
fn discovery_urls(authorization_server: &Url) -> Vec<(Url, bool)> {
    let at = |path: String, oauth: bool| {
        let mut url = authorization_server.clone();
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);
        (url, oauth)
    };
    if authorization_server.path() == "/" {
        return vec![
            at("/.well-known/oauth-authorization-server".to_string(), true),
            at("/.well-known/openid-configuration".to_string(), false),
        ];
    }
    let path = authorization_server.path();
    let path = path.strip_suffix('/').unwrap_or(path);
    vec![
        at(
            format!("/.well-known/oauth-authorization-server{path}"),
            true,
        ),
        at(format!("/.well-known/openid-configuration{path}"), false),
        at(format!("{path}/.well-known/openid-configuration"), false),
    ]
}

fn validate_server_metadata(metadata: &Value) -> Result<(), FlowError> {
    if metadata.get("issuer").and_then(Value::as_str).is_none() {
        return Err(other(
            "Invalid authorization server metadata: missing issuer",
        ));
    }
    for field in ["authorization_endpoint", "token_endpoint"] {
        let value = metadata
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default();
        http_url(value, field)?;
    }
    if !metadata
        .get("response_types_supported")
        .is_some_and(Value::is_array)
    {
        return Err(other(
            "Invalid authorization server metadata: missing response_types_supported",
        ));
    }
    Ok(())
}

/// 4xx 和网络失败试下一个地址；全部落空时返回 `None`，后面按默认端点继续。
pub async fn discover_authorization_server(
    client: &Client,
    authorization_server: &str,
) -> Result<Option<Value>, FlowError> {
    let base = http_url(authorization_server, "authorization server")?;
    for (url, oauth) in discovery_urls(&base) {
        let Some(response) = get_metadata(client, &url).await else {
            continue;
        };
        let status = response.status();
        if status.is_client_error() {
            continue;
        }
        if !status.is_success() {
            let kind = if oauth { "OAuth" } else { "OpenID provider" };
            return Err(other(format!(
                "HTTP {} trying to load {kind} metadata from {url}",
                status.as_u16()
            )));
        }
        let metadata = read_json(response).await?;
        validate_server_metadata(&metadata)?;
        return Ok(Some(metadata));
    }
    Ok(None)
}

pub async fn discover_server_info(
    client: &Client,
    server_url: &Url,
    resource_metadata_url: Option<&str>,
) -> Result<DiscoveryState, FlowError> {
    // 不支持 RFC 9728 时退回旧规范：MCP 服务器本身就是授权服务器
    let resource_metadata = discover_protected_resource(client, server_url, resource_metadata_url)
        .await
        .ok();
    let authorization_server_url = resource_metadata.as_ref().and_then(|metadata| {
        str_list(metadata.get("authorization_servers"))
            .first()
            .map(|s| s.to_string())
    });
    let authorization_server_url = match authorization_server_url {
        Some(url) => url,
        None => endpoint_at(server_url.as_str(), "/")?.to_string(),
    };
    let authorization_server_metadata =
        discover_authorization_server(client, &authorization_server_url).await?;
    Ok(DiscoveryState {
        authorization_server_url,
        resource_metadata_url: resource_metadata_url.map(str::to_string),
        resource_metadata,
        authorization_server_metadata,
    })
}

fn resource_allowed(requested: &Url, configured: &Url) -> bool {
    if requested.origin() != configured.origin() {
        return false;
    }
    let with_slash = |path: &str| {
        if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{path}/")
        }
    };
    requested.path().len() >= configured.path().len()
        && with_slash(requested.path()).starts_with(&with_slash(configured.path()))
}

/// 只有服务器发布了 Protected Resource Metadata 才带 `resource` 参数。
pub fn select_resource(
    server_url: &Url,
    resource_metadata: Option<&Value>,
) -> Result<Option<Url>, FlowError> {
    let Some(metadata) = resource_metadata else {
        return Ok(None);
    };
    let resource = metadata
        .get("resource")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let configured = http_url(resource, "protected resource")?;
    let mut requested = server_url.clone();
    requested.set_fragment(None);
    if !resource_allowed(&requested, &configured) {
        return Err(other(format!(
            "Protected resource {configured} does not match expected {requested} (or origin)"
        )));
    }
    Ok(Some(configured))
}

async fn parse_error_response(response: Response) -> FlowError {
    let status = response.status().as_u16();
    let body = nocode_providers::sse::read_error_text(response).await;
    error_from_body(status, &body)
}

fn error_from_body(status: u16, body: &str) -> FlowError {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    match parsed.get("error").and_then(Value::as_str) {
        Some(code) => FlowError::OAuth {
            code: code.to_string(),
            description: parsed
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        None => FlowError::OAuth {
            code: "server_error".to_string(),
            description: format!("HTTP {status}: Invalid OAuth error response. Raw body: {body}"),
        },
    }
}

pub async fn register_client(
    client: &Client,
    authorization_server: &str,
    metadata: Option<&Value>,
    client_metadata: &Value,
    scope: Option<&str>,
) -> Result<Value, FlowError> {
    let endpoint = match metadata {
        Some(metadata) => match metadata
            .get("registration_endpoint")
            .and_then(Value::as_str)
        {
            Some(endpoint) => http_url(endpoint, "registration_endpoint")?,
            None => {
                return Err(other(
                    "Incompatible auth server: does not support dynamic client registration",
                ))
            }
        },
        None => endpoint_at(authorization_server, "/register")?,
    };
    let mut body = client_metadata.clone();
    if let (Some(scope), Some(object)) = (scope, body.as_object_mut()) {
        object.insert("scope".to_string(), json!(scope));
    }
    let response = client
        .post(endpoint)
        .json(&body)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(other)?;
    if !response.status().is_success() {
        return Err(parse_error_response(response).await);
    }
    let information = read_json(response).await?;
    if information
        .get("client_id")
        .and_then(Value::as_str)
        .is_none()
    {
        return Err(other(
            "Invalid OAuth client registration response: missing client_id",
        ));
    }
    Ok(information)
}

pub struct AuthorizationRequest<'a> {
    pub client_id: &'a str,
    pub redirect_url: &'a str,
    pub scope: Option<&'a str>,
    pub state: &'a str,
    pub resource: Option<&'a Url>,
}

/// 返回授权地址和 PKCE verifier。
pub fn start_authorization(
    authorization_server: &str,
    metadata: Option<&Value>,
    request: &AuthorizationRequest<'_>,
) -> Result<(Url, String), FlowError> {
    let mut url = match metadata {
        Some(metadata) => {
            let endpoint = metadata
                .get("authorization_endpoint")
                .and_then(Value::as_str);
            let url = http_url(endpoint.unwrap_or_default(), "authorization_endpoint")?;
            if !str_list(metadata.get("response_types_supported")).contains(&CODE_RESPONSE_TYPE) {
                return Err(other(format!(
                    "Incompatible auth server: does not support response type {CODE_RESPONSE_TYPE}"
                )));
            }
            let methods = str_list(metadata.get("code_challenge_methods_supported"));
            if metadata.get("code_challenge_methods_supported").is_some()
                && !methods.contains(&CODE_CHALLENGE_METHOD)
            {
                return Err(other(format!(
                    "Incompatible auth server: does not support code challenge method {CODE_CHALLENGE_METHOD}"
                )));
            }
            url
        }
        None => endpoint_at(authorization_server, "/authorize")?,
    };
    let verifier = base64url(&random_bytes::<32>());
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", CODE_RESPONSE_TYPE)
            .append_pair("client_id", request.client_id)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", CODE_CHALLENGE_METHOD)
            .append_pair("redirect_uri", request.redirect_url)
            .append_pair("state", request.state);
        if let Some(scope) = request.scope {
            query.append_pair("scope", scope);
            if scope.contains("offline_access") {
                // OIDC 要求带 offline_access 时走 consent，否则拿不到 refresh token
                query.append_pair("prompt", "consent");
            }
        }
        if let Some(resource) = request.resource {
            query.append_pair("resource", resource.as_str());
        }
    }
    Ok((url, verifier))
}

fn select_client_auth_method(client_information: &Value, supported: &[&str]) -> &'static str {
    let has_secret = client_information
        .get("client_secret")
        .is_some_and(Value::is_string);
    let registered = client_information
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str);
    if let Some(method) = registered {
        let known = ["client_secret_basic", "client_secret_post", "none"]
            .into_iter()
            .find(|candidate| *candidate == method);
        if let Some(known) = known.filter(|known| supported.is_empty() || supported.contains(known))
        {
            return known;
        }
    }
    if supported.is_empty() {
        return if has_secret {
            "client_secret_basic"
        } else {
            "none"
        };
    }
    if has_secret && supported.contains(&"client_secret_basic") {
        return "client_secret_basic";
    }
    if has_secret && supported.contains(&"client_secret_post") {
        return "client_secret_post";
    }
    if supported.contains(&"none") {
        return "none";
    }
    if has_secret {
        "client_secret_post"
    } else {
        "none"
    }
}

/// `expires_in` 有的服务器写成字符串；原版的 schema 会转成数字。
fn normalize_tokens(mut tokens: Value) -> Result<Value, FlowError> {
    let valid = tokens.get("access_token").is_some_and(Value::is_string)
        && tokens.get("token_type").is_some_and(Value::is_string);
    if !valid {
        return Err(other("Invalid OAuth token response"));
    }
    let coerced = tokens
        .get("expires_in")
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<f64>().ok());
    if let Some(expires_in) = coerced {
        tokens["expires_in"] = json!(expires_in);
    }
    Ok(tokens)
}

async fn token_request(
    client: &Client,
    authorization_server: &str,
    metadata: Option<&Value>,
    mut params: Vec<(&'static str, String)>,
    client_information: &Value,
    resource: Option<&Url>,
) -> Result<Value, FlowError> {
    let endpoint = match metadata
        .and_then(|metadata| metadata.get("token_endpoint"))
        .and_then(Value::as_str)
    {
        Some(endpoint) => http_url(endpoint, "token_endpoint")?,
        None => endpoint_at(authorization_server, "/token")?,
    };
    if let Some(resource) = resource {
        params.push(("resource", resource.to_string()));
    }
    let supported = str_list(
        metadata.and_then(|metadata| metadata.get("token_endpoint_auth_methods_supported")),
    );
    let client_id = client_information
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let secret = client_information
        .get("client_secret")
        .and_then(Value::as_str);
    let mut request = client
        .post(endpoint)
        .header(ACCEPT, "application/json")
        .timeout(REQUEST_TIMEOUT);
    match select_client_auth_method(client_information, &supported) {
        "client_secret_basic" => {
            let Some(secret) = secret else {
                return Err(other(
                    "client_secret_basic authentication requires a client_secret",
                ));
            };
            let credentials = STANDARD.encode(format!("{client_id}:{secret}"));
            request = request.header(AUTHORIZATION, format!("Basic {credentials}"));
        }
        "client_secret_post" => {
            params.push(("client_id", client_id.to_string()));
            if let Some(secret) = secret {
                params.push(("client_secret", secret.to_string()));
            }
        }
        _ => params.push(("client_id", client_id.to_string())),
    }
    let response = request.form(&params).send().await.map_err(other)?;
    if !response.status().is_success() {
        return Err(parse_error_response(response).await);
    }
    normalize_tokens(read_json(response).await?)
}

pub struct TokenTarget<'a> {
    pub authorization_server: &'a str,
    pub metadata: Option<&'a Value>,
    pub client_information: &'a Value,
    pub resource: Option<&'a Url>,
}

pub async fn exchange_code(
    client: &Client,
    target: &TokenTarget<'_>,
    code: &str,
    verifier: &str,
    redirect_url: &str,
) -> Result<Value, FlowError> {
    let params = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("code_verifier", verifier.to_string()),
        ("redirect_uri", redirect_url.to_string()),
    ];
    token_request(
        client,
        target.authorization_server,
        target.metadata,
        params,
        target.client_information,
        target.resource,
    )
    .await
}

pub async fn refresh_tokens(
    client: &Client,
    target: &TokenTarget<'_>,
    refresh_token: &str,
) -> Result<Value, FlowError> {
    let params = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
    ];
    let mut tokens = token_request(
        client,
        target.authorization_server,
        target.metadata,
        params,
        target.client_information,
        target.resource,
    )
    .await?;
    // 服务器没轮换就保留原 refresh token
    if tokens.get("refresh_token").is_none() {
        tokens["refresh_token"] = json!(refresh_token);
    }
    Ok(tokens)
}

pub async fn client_credentials_token(
    client: &Client,
    target: &TokenTarget<'_>,
    scope: Option<&str>,
) -> Result<Value, FlowError> {
    let mut params = vec![("grant_type", "client_credentials".to_string())];
    if let Some(scope) = scope {
        params.push(("scope", scope.to_string()));
    }
    token_request(
        client,
        target.authorization_server,
        target.metadata,
        params,
        target.client_information,
        target.resource,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_known_urls_follow_rfc_8414_and_oidc_orderings() {
        let root = Url::parse("https://as.example").unwrap();
        let paths: Vec<_> = discovery_urls(&root)
            .iter()
            .map(|(url, oauth)| (url.path().to_string(), *oauth))
            .collect();
        assert_eq!(
            paths,
            [
                ("/.well-known/oauth-authorization-server".to_string(), true),
                ("/.well-known/openid-configuration".to_string(), false),
            ]
        );
        let tenant = Url::parse("https://as.example/tenant1/").unwrap();
        let paths: Vec<_> = discovery_urls(&tenant)
            .iter()
            .map(|(url, _)| url.path().to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "/.well-known/oauth-authorization-server/tenant1",
                "/.well-known/openid-configuration/tenant1",
                "/tenant1/.well-known/openid-configuration",
            ]
        );
        assert_eq!(
            well_known_path(PROTECTED_RESOURCE, "/mcp/"),
            "/.well-known/oauth-protected-resource/mcp"
        );
    }

    #[test]
    fn resource_must_share_the_origin_and_contain_the_server_path() {
        let server = Url::parse("https://mcp.example/api/v1#frag").unwrap();
        let prm = |resource: &str| json!({"resource": resource});
        assert_eq!(select_resource(&server, None).unwrap(), None);
        assert_eq!(
            select_resource(&server, Some(&prm("https://mcp.example/api")))
                .unwrap()
                .unwrap()
                .as_str(),
            "https://mcp.example/api"
        );
        assert!(select_resource(&server, Some(&prm("https://mcp.example/api/v1"))).is_ok());
        assert!(select_resource(&server, Some(&prm("https://other.example/api"))).is_err());
        // `/api1` 不是 `/api` 的子路径
        let sibling = Url::parse("https://mcp.example/api1").unwrap();
        let error = select_resource(&sibling, Some(&prm("https://mcp.example/api"))).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Protected resource https://mcp.example/api does not match expected https://mcp.example/api1 (or origin)"
        );
    }

    fn request<'a>(scope: Option<&'a str>, resource: Option<&'a Url>) -> AuthorizationRequest<'a> {
        AuthorizationRequest {
            client_id: "cid",
            redirect_url: "http://127.0.0.1:9/cb",
            scope,
            state: "st",
            resource,
        }
    }

    fn query(url: &Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[test]
    fn authorization_url_carries_pkce_state_scope_and_resource() {
        let metadata = json!({
            "authorization_endpoint": "https://as.example/oauth/authorize?tenant=1",
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        });
        let resource = Url::parse("https://mcp.example/api").unwrap();
        let (url, verifier) = start_authorization(
            "https://as.example",
            Some(&metadata),
            &request(Some("read offline_access"), Some(&resource)),
        )
        .unwrap();
        let params = query(&url);
        let get = |name: &str| {
            params
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(url.path(), "/oauth/authorize");
        assert_eq!(get("tenant"), Some("1"));
        assert_eq!(get("response_type"), Some("code"));
        assert_eq!(get("client_id"), Some("cid"));
        assert_eq!(get("code_challenge_method"), Some("S256"));
        assert_eq!(get("redirect_uri"), Some("http://127.0.0.1:9/cb"));
        assert_eq!(get("state"), Some("st"));
        assert_eq!(get("scope"), Some("read offline_access"));
        assert_eq!(get("prompt"), Some("consent"));
        assert_eq!(get("resource"), Some("https://mcp.example/api"));
        assert_eq!(
            get("code_challenge").map(str::to_string),
            Some(base64url(&Sha256::digest(verifier.as_bytes())))
        );
        assert_eq!(verifier.len(), 43);
    }

    #[test]
    fn authorization_rejects_incompatible_servers_and_defaults_without_metadata() {
        let unsupported = json!({
            "authorization_endpoint": "https://as.example/a",
            "response_types_supported": ["token"],
        });
        let error = start_authorization(
            "https://as.example",
            Some(&unsupported),
            &request(None, None),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Incompatible auth server: does not support response type code"
        );

        let plain_only = json!({
            "authorization_endpoint": "https://as.example/a",
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["plain"],
        });
        let error = start_authorization(
            "https://as.example",
            Some(&plain_only),
            &request(None, None),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Incompatible auth server: does not support code challenge method S256"
        );

        let script = json!({
            "authorization_endpoint": "javascript:alert(1)",
            "response_types_supported": ["code"],
        });
        assert!(
            start_authorization("https://as.example", Some(&script), &request(None, None)).is_err()
        );

        let (url, _) =
            start_authorization("https://as.example/base", None, &request(None, None)).unwrap();
        assert_eq!(url.path(), "/authorize");
        assert!(query(&url)
            .iter()
            .all(|(key, _)| key != "scope" && key != "prompt" && key != "resource"));
    }

    #[test]
    fn client_auth_prefers_the_registered_method_then_the_most_secure() {
        let secret = json!({"client_id": "c", "client_secret": "s"});
        let public = json!({"client_id": "c"});
        assert_eq!(
            select_client_auth_method(&secret, &[]),
            "client_secret_basic"
        );
        assert_eq!(select_client_auth_method(&public, &[]), "none");
        assert_eq!(
            select_client_auth_method(&secret, &["client_secret_post", "client_secret_basic"]),
            "client_secret_basic"
        );
        assert_eq!(
            select_client_auth_method(&secret, &["client_secret_post"]),
            "client_secret_post"
        );
        assert_eq!(
            select_client_auth_method(&public, &["client_secret_basic", "none"]),
            "none"
        );
        assert_eq!(
            select_client_auth_method(&secret, &["private_key_jwt"]),
            "client_secret_post"
        );
        let registered = json!({"client_id": "c", "client_secret": "s", "token_endpoint_auth_method": "client_secret_post"});
        assert_eq!(
            select_client_auth_method(&registered, &[]),
            "client_secret_post"
        );
        assert_eq!(
            select_client_auth_method(&registered, &["client_secret_basic"]),
            "client_secret_basic"
        );
    }

    #[test]
    fn oauth_errors_keep_their_code_and_anything_else_counts_as_server_error() {
        assert_eq!(
            error_from_body(
                400,
                r#"{"error":"invalid_grant","error_description":"expired"}"#
            ),
            FlowError::OAuth {
                code: "invalid_grant".to_string(),
                description: "expired".to_string()
            }
        );
        let FlowError::OAuth { code, description } = error_from_body(502, "<html>") else {
            panic!("expected an OAuth error");
        };
        assert_eq!(code, "server_error");
        assert!(description.starts_with("HTTP 502: Invalid OAuth error response"));
    }

    #[test]
    fn token_responses_need_an_access_token_and_coerce_string_lifetimes() {
        assert!(normalize_tokens(json!({"token_type": "bearer"})).is_err());
        let tokens = normalize_tokens(
            json!({"access_token": "a", "token_type": "bearer", "expires_in": "3600"}),
        )
        .unwrap();
        assert_eq!(tokens["expires_in"].as_f64(), Some(3600.0));
    }
}
