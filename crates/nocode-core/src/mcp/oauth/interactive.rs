//! 交互授权事务。
//!
//! 不碰 MCP 传输：discovery → 动态注册 → 授权地址 → 等回调 → 换 token，成功后由连接层重新
//! 握手。事务内的约束都来自原版踩过的坑：
//! - 没配静态 clientId 就每次重新注册：持久化的 client 锁死在注册时的随机端口，授权服务器
//!   看到「旧 client + 新 redirect_uri」会就地报错，回调永远不到。
//! - 注册结果和 PKCE verifier 只留在内存：client 只有和这次换到的 token 成对才有意义。
//! - 只有「等人点授权」这一段有超时；换 token 一律等到结束，否则 token 已返回却放了锁。

use std::time::{Duration, Instant};

use reqwest::{Client, Url};
use serde_json::{json, Value};

use super::callback::CallbackServer;
use super::credentials::{
    delete_pending_if_owned, issuers_match, load_discovery, load_generation, load_pending,
    publish_credentials, publish_pending, save_discovery, PendingAuthorization,
};
use super::flow::{
    discover_authorization_server, discover_protected_resource, discover_server_info,
    exchange_code, register_client, select_resource, start_authorization, AuthorizationRequest,
    DiscoveryState, TokenTarget,
};
use super::refresh::lock_path;
use super::store::{
    acquire_file_lock, base64url, now_ms, random_bytes, sha256_hex, to_hex, CredentialStore,
    FileLock, LockError,
};
use super::CodeConfig;

/// 授权事务的全局寿命；和调用方愿意等多久无关。
pub const TRANSACTION_TTL: Duration = Duration::from_secs(5 * 60);
const FOLLOWER_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// 不能是 0：竞争时要先做一次 owner 存活检查，持锁进程崩溃后才不会永久卡死。
const LEASE_MAX_WAIT_MS: u64 = 250;
const LEASE_RETRY_DELAYS_MS: [u64; 1] = [25];
const LEASE_OWNERLESS_GRACE_MS: u64 = 100;

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// 本次调用完成授权，凭据已发布。
    Authorized,
    /// 另一个事务已完成授权。
    AlreadyAuthorized,
    /// 别的事务还在进行，本调用等到事务寿命结束也没等到结果。
    Pending,
    Failed(String),
}

pub struct Transaction<'a> {
    pub store: &'a CredentialStore,
    pub http: Client,
    pub server: &'a str,
    pub server_url: &'a str,
    pub config: &'a CodeConfig,
    pub key_prefix: &'a str,
    /// 编排层算好的最终 scope；注册和授权请求必须用同一个值。
    pub requested_scope: Option<String>,
    pub resource_metadata_url: Option<String>,
    pub ttl: Duration,
    pub notify: &'a (dyn Fn(String) + Send + Sync),
}

fn has_newer(current: Option<&str>, baseline: Option<&str>) -> bool {
    current.is_some() && current != baseline
}

async fn try_acquire_lease(
    store: &CredentialStore,
    prefix: &str,
) -> Result<Option<FileLock>, String> {
    let path = lock_path(store.path(), prefix, "authz");
    match acquire_file_lock(
        &path,
        &LEASE_RETRY_DELAYS_MS,
        LEASE_OWNERLESS_GRACE_MS,
        LEASE_MAX_WAIT_MS,
    )
    .await
    {
        Ok(lease) => Ok(Some(lease)),
        Err(LockError::Timeout(_)) => Ok(None),
        // 凭据目录不可写时交互授权不可能成功，必须上报
        Err(LockError::Io(error)) => Err(error.to_string()),
    }
}

/// 同一份凭据只有一个 leader；其余调用跟随，把 leader 发布的授权地址投影到自己的状态。
pub async fn run(tx: &Transaction<'_>) -> Result<Outcome, String> {
    let error_text = |error: super::McpError| error.to_string();
    let baseline = load_generation(tx.store, tx.key_prefix).map_err(error_text)?;
    let Some(lease) = try_acquire_lease(tx.store, tx.key_prefix).await? else {
        return follow(tx, baseline.as_deref()).await;
    };
    let attempt_id = to_hex(&random_bytes::<16>());
    // 锁内重读：等 lease 期间别人可能已经完成授权
    let current = load_generation(tx.store, tx.key_prefix).map_err(error_text)?;
    let outcome = if has_newer(current.as_deref(), baseline.as_deref()) {
        Outcome::AlreadyAuthorized
    } else {
        lead(tx, &attempt_id, baseline.as_deref()).await
    };
    let _ = delete_pending_if_owned(tx.store, tx.key_prefix, &attempt_id).await;
    drop(lease);
    Ok(outcome)
}

async fn follow(tx: &Transaction<'_>, baseline: Option<&str>) -> Result<Outcome, String> {
    let deadline = Instant::now() + tx.ttl;
    let mut projected: Option<String> = None;
    tracing::info!(server = %tx.server, "MCP OAuth authorization is already in progress elsewhere");
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Outcome::Pending);
        }
        let current = load_generation(tx.store, tx.key_prefix).map_err(|e| e.to_string())?;
        if has_newer(current.as_deref(), baseline) {
            return Ok(Outcome::AlreadyAuthorized);
        }
        let pending = load_pending(tx.store, tx.key_prefix).map_err(|e| e.to_string())?;
        if let Some(pending) = pending {
            if projected.as_deref() != Some(pending.authorization_url.as_str()) {
                (tx.notify)(pending.authorization_url.clone());
                projected = Some(pending.authorization_url);
            }
        }
        tokio::time::sleep(FOLLOWER_POLL_INTERVAL.min(remaining)).await;
    }
}

async fn lead(tx: &Transaction<'_>, attempt_id: &str, baseline: Option<&str>) -> Outcome {
    let state = base64url(&random_bytes::<24>());
    let callback_path =
        super::normalize_callback_path(tx.config.redirect_path.as_deref(), tx.server);
    // 每次都重新 listen：fresh 注册会把当前端口写进 redirect_uris
    let mut callback = match CallbackServer::bind(callback_path, state.clone()).await {
        Ok(callback) => callback,
        Err(error) => {
            tracing::warn!(server = %tx.server, %error, "MCP OAuth callback listener failed");
            return Outcome::Failed(error.to_string());
        }
    };
    match grant(tx, &mut callback, &state, attempt_id, baseline).await {
        Ok(()) => {
            tracing::info!(server = %tx.server, "MCP OAuth authorization completed");
            Outcome::Authorized
        }
        Err(error) => {
            let published = load_generation(tx.store, tx.key_prefix).ok().flatten();
            if has_newer(published.as_deref(), baseline) {
                return Outcome::AlreadyAuthorized;
            }
            tracing::warn!(server = %tx.server, %error, "MCP OAuth authorization failed");
            Outcome::Failed(error)
        }
    }
}

fn client_metadata(tx: &Transaction<'_>, redirect_url: &str) -> Value {
    let client_name = tx
        .config
        .client_name
        .clone()
        .unwrap_or_else(|| format!("mcp-client ({})", tx.server));
    let mut metadata = json!({
        "client_name": client_name,
        "grant_types": ["authorization_code", "refresh_token"],
        "redirect_uris": [redirect_url],
        "response_types": ["code"],
    });
    if tx.config.client_secret.is_some() {
        metadata["token_endpoint_auth_method"] = json!("client_secret_basic");
    }
    if let Some(scope) = tx.requested_scope.as_ref().or(tx.config.scope.as_ref()) {
        metadata["scope"] = json!(scope);
    }
    metadata
}

/// 缓存记录优先，缺的元数据补上；缓存里没有就完整发现一次。事务内只用返回的这份，
/// 共享记录可能被别的进程改写。
async fn resolve_discovery(
    tx: &Transaction<'_>,
    server_url: &Url,
) -> Result<DiscoveryState, String> {
    let error_text = |error: super::McpError| error.to_string();
    let cached = load_discovery(tx.store, tx.key_prefix, None).map_err(error_text)?;
    let hint = tx.resource_metadata_url.clone().or_else(|| {
        cached
            .as_ref()
            .and_then(|state| state.resource_metadata_url.clone())
    });
    let Some(mut state) = cached else {
        let state = discover_server_info(&tx.http, server_url, hint.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        save_discovery(tx.store, tx.key_prefix, &state)
            .await
            .map_err(error_text)?;
        return Ok(state);
    };
    let mut enriched = false;
    if state.authorization_server_metadata.is_none() {
        state.authorization_server_metadata =
            discover_authorization_server(&tx.http, &state.authorization_server_url)
                .await
                .map_err(|e| e.to_string())?;
        enriched = state.authorization_server_metadata.is_some();
    }
    if state.resource_metadata.is_none() {
        if let Ok(metadata) =
            discover_protected_resource(&tx.http, server_url, hint.as_deref()).await
        {
            state.resource_metadata = Some(metadata);
            enriched = true;
        }
    }
    if enriched {
        save_discovery(tx.store, tx.key_prefix, &state)
            .await
            .map_err(error_text)?;
    }
    Ok(state)
}

/// scope 的优先级：编排层给的值 → 资源服务器声明的 `scopes_supported`。
fn resolve_scope(tx: &Transaction<'_>, discovery: &DiscoveryState) -> Option<String> {
    let requested = tx.requested_scope.clone().filter(|scope| !scope.is_empty());
    requested.or_else(|| {
        let supported = discovery
            .resource_metadata
            .as_ref()?
            .get("scopes_supported")?
            .as_array()?;
        let scopes: Vec<&str> = supported.iter().filter_map(Value::as_str).collect();
        (!scopes.is_empty()).then(|| scopes.join(" "))
    })
}

fn static_client(config: &CodeConfig) -> Option<Value> {
    let client_id = config.client_id.as_ref()?;
    let mut client = json!({"client_id": client_id});
    if let Some(secret) = &config.client_secret {
        client["client_secret"] = json!(secret);
    }
    Some(client)
}

async fn grant(
    tx: &Transaction<'_>,
    callback: &mut CallbackServer,
    state: &str,
    attempt_id: &str,
    baseline: Option<&str>,
) -> Result<(), String> {
    let server_url = Url::parse(tx.server_url).map_err(|e| e.to_string())?;
    let redirect_url = callback.url().to_string();
    let discovery = resolve_discovery(tx, &server_url).await?;
    let authorization_server = discovery.authorization_server_url.as_str();
    let metadata = discovery.authorization_server_metadata.as_ref();
    let resource = select_resource(&server_url, discovery.resource_metadata.as_ref())
        .map_err(|e| e.to_string())?;
    let scope = resolve_scope(tx, &discovery);

    let client = match static_client(tx.config) {
        Some(client) => client,
        None => register_client(
            &tx.http,
            authorization_server,
            metadata,
            &client_metadata(tx, &redirect_url),
            scope.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?,
    };
    let client_id = client
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (authorization_url, verifier) = start_authorization(
        authorization_server,
        metadata,
        &AuthorizationRequest {
            client_id,
            redirect_url: &redirect_url,
            scope: scope.as_deref(),
            state,
            resource: resource.as_ref(),
        },
    )
    .map_err(|e| e.to_string())?;

    let expires_at = now_ms() + i64::try_from(tx.ttl.as_millis()).unwrap_or(i64::MAX / 2);
    let pending = PendingAuthorization {
        attempt_id: attempt_id.to_string(),
        authorization_url: authorization_url.to_string(),
        baseline_generation: baseline.map(str::to_string),
        expires_at,
        state: state.to_string(),
    };
    publish_pending(tx.store, tx.key_prefix, &pending)
        .await
        .map_err(|e| e.to_string())?;
    tracing::info!(server = %tx.server, "MCP OAuth authorization required");
    (tx.notify)(pending.authorization_url);

    let response = tokio::time::timeout(tx.ttl, callback.wait())
        .await
        .map_err(|_| format!("MCP server {} OAuth authorization timed out", tx.server))??;
    if let Some(iss) = &response.iss {
        // RFC 9207：回调必须来自发起授权的那个授权服务器，防混淆攻击
        let expected = metadata
            .and_then(|metadata| metadata.get("issuer"))
            .and_then(Value::as_str)
            .unwrap_or(authorization_server);
        if !issuers_match(iss, expected) {
            return Err(format!(
                "MCP server {} OAuth callback came from an unexpected issuer: {iss}",
                tx.server
            ));
        }
    }
    let target = TokenTarget {
        authorization_server,
        metadata,
        client_information: &client,
        resource: resource.as_ref(),
    };
    let tokens = exchange_code(&tx.http, &target, &response.code, &verifier, &redirect_url)
        .await
        .map_err(|e| e.to_string())?;
    publish_credentials(
        tx.store,
        tx.key_prefix,
        &client,
        Some(authorization_server),
        &sha256_hex(state),
        &tokens,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}
