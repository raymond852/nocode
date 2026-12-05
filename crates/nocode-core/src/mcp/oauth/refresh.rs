//! access token 刷新。
//!
//! 多个进程共享一份凭据：token 过期时各自用同一个 refresh token 刷新，会撞上授权服务器的
//! 轮换重用检测，整个 token 家族被撤销。所以刷新放在跨进程单飞锁里，等到锁后先看别人是否
//! 已经刷新过。

use std::path::{Path, PathBuf};

use reqwest::{Client, Url};
use serde_json::Value;

use super::credentials::{
    invalidate_credentials, load_discovery, load_pair, publish_credentials, save_discovery,
    CredentialPair, InvalidationScope,
};
use super::flow::{discover_server_info, refresh_tokens, select_resource, FlowError, TokenTarget};
use super::store::{
    acquire_file_lock, CredentialStore, LockError, LOCK_OWNERLESS_GRACE_MS, LOCK_RETRY_DELAYS_MS,
};

/// 必须盖住锁内的网络预算，否则等待者会在 winner 发布结果前就超时。
const REFRESH_LOCK_MAX_WAIT_MS: u64 = 45_000;

pub struct RefreshInput<'a> {
    pub store: &'a CredentialStore,
    pub http: &'a Client,
    pub key_prefix: &'a str,
    pub server: &'a str,
    pub server_url: &'a str,
    /// 静态配置的 clientId：它被拒绝时交互授权救不回来。
    pub static_client_id: Option<&'a str>,
    /// 由 401 触发。决定网络失败时的语义：主动刷新可以先用现值，401 之后不行。
    pub reactive: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RefreshError {
    /// 只能交互授权，括号里是原因。
    Interactive(&'static str),
    /// 临时故障：grant 没失效，保留凭据。
    Temporary,
    /// 配置错误或凭据文件读写失败。
    Fatal(String),
}

fn sanitize_key_prefix(prefix: &str) -> String {
    prefix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// 锁文件名只含 hash 和连字符（Windows 文件名不允许冒号）；独立于凭据文件的锁路径，
/// 否则锁内发布凭据时会自重入死锁。
pub fn lock_path(credentials: &Path, prefix: &str, suffix: &str) -> PathBuf {
    let directory = credentials.parent().unwrap_or_else(|| Path::new("."));
    directory.join(format!("{}.{suffix}", sanitize_key_prefix(prefix)))
}

fn fatal(error: impl std::fmt::Display) -> RefreshError {
    RefreshError::Fatal(error.to_string())
}

/// 在跨进程锁内刷新，返回可用的 access token。
pub async fn refresh_under_lock(input: &RefreshInput<'_>) -> Result<String, RefreshError> {
    let observed = load_pair(input.store, input.key_prefix)
        .map_err(fatal)?
        .and_then(|pair| pair.generation);
    let path = lock_path(input.store.path(), input.key_prefix, "refresh");
    let lock = acquire_file_lock(
        &path,
        &LOCK_RETRY_DELAYS_MS,
        LOCK_OWNERLESS_GRACE_MS,
        REFRESH_LOCK_MAX_WAIT_MS,
    )
    .await;
    match lock {
        Ok(_lock) => refresh_locked(input, observed.as_deref()).await,
        Err(LockError::Io(error)) => Err(fatal(error)),
        Err(LockError::Timeout(_)) => {
            // 等锁超时不代表刷新失败：winner 可能已经发布了结果
            let current = load_pair(input.store, input.key_prefix).map_err(fatal)?;
            match current.filter(|pair| pair.generation != observed) {
                Some(pair) if pair.access_token().is_some() => {
                    Ok(pair.access_token().unwrap_or_default().to_string())
                }
                _ => Err(RefreshError::Temporary),
            }
        }
    }
}

async fn refresh_locked(
    input: &RefreshInput<'_>,
    observed: Option<&str>,
) -> Result<String, RefreshError> {
    let current = load_pair(input.store, input.key_prefix).map_err(fatal)?;
    let Some(current) = current.filter(|pair| pair.tokens.is_some()) else {
        return Err(RefreshError::Interactive("no_credentials"));
    };
    // 合并：等锁期间别人刷新过就直接用，这是躲开重用检测的关键
    if current.generation.as_deref() != observed {
        if let Some(access) = current.access_token() {
            return Ok(access.to_string());
        }
    }
    let (Some(refresh_token), Some(client)) =
        (current.refresh_token(), &current.client_information)
    else {
        return Err(RefreshError::Interactive("no_refresh_token"));
    };

    let resolved = match resolve_metadata(input, &current).await {
        Ok(resolved) => resolved,
        // discovery 失败绝不能当作 grant 失效
        Err(error) => {
            tracing::debug!(server = %input.server, %error, "MCP OAuth discovery failed");
            return fail_soft(input, &current);
        }
    };
    let target = TokenTarget {
        authorization_server: &resolved.authorization_server,
        metadata: resolved.metadata.as_ref(),
        client_information: client,
        resource: resolved.resource.as_ref(),
    };
    match refresh_tokens(input.http, &target, refresh_token).await {
        Ok(tokens) => {
            let published_by = format!("refresh:{}", input.key_prefix);
            publish_credentials(
                input.store,
                input.key_prefix,
                client,
                current.issuer.as_deref(),
                &published_by,
                &tokens,
            )
            .await
            .map_err(fatal)?;
            let access = tokens
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(access.to_string())
        }
        Err(error) => handle_failure(input, &current, error).await,
    }
}

async fn handle_failure(
    input: &RefreshInput<'_>,
    current: &CredentialPair,
    error: FlowError,
) -> Result<String, RefreshError> {
    let code = match &error {
        FlowError::OAuth { code, .. } => Some(code.as_str()),
        FlowError::Other(_) => None,
    };
    tracing::warn!(
        server = %input.server,
        oauth_error = code.unwrap_or(""),
        reactive = input.reactive,
        "MCP OAuth access token refresh failed"
    );
    match code {
        Some("invalid_grant") => {
            // 确定性失效：清 token、保留 client 作为重新授权的种子
            invalidate(input, current, InvalidationScope::Tokens).await?;
            Err(RefreshError::Interactive("invalid_grant"))
        }
        Some("invalid_client" | "unauthorized_client") => {
            if input.static_client_id.is_some() {
                // 交互授权还会用同一个 client，只会形成循环：按配置错误上报
                return Err(RefreshError::Fatal(format!(
                    "MCP server {} OAuth client was rejected by the authorization server (invalid_client). The configured clientId is not usable; fix the MCP oauth configuration.",
                    input.server
                )));
            }
            invalidate(input, current, InvalidationScope::All).await?;
            Err(RefreshError::Interactive("invalid_client"))
        }
        _ => fail_soft(input, current),
    }
}

async fn invalidate(
    input: &RefreshInput<'_>,
    current: &CredentialPair,
    scope: InvalidationScope,
) -> Result<(), RefreshError> {
    if let Some(raw) = &current.raw {
        invalidate_credentials(input.store, input.key_prefix, raw, scope)
            .await
            .map_err(fatal)?;
    }
    Ok(())
}

/// 非确定性失败（网络、5xx）。主动刷新时现值还没被拒绝，继续用，由 401 做最终裁决；
/// 401 之后现值刚被拒绝，返回它必然再 401，也不能误判成要交互授权。
fn fail_soft(input: &RefreshInput<'_>, current: &CredentialPair) -> Result<String, RefreshError> {
    match current.access_token() {
        Some(access) if !input.reactive => Ok(access.to_string()),
        _ => Err(RefreshError::Temporary),
    }
}

struct ResolvedMetadata {
    authorization_server: String,
    metadata: Option<Value>,
    resource: Option<Url>,
}

/// `resource` 也要带进刷新请求（RFC 8707），否则受众绑定丢失。
async fn resolve_metadata(
    input: &RefreshInput<'_>,
    current: &CredentialPair,
) -> Result<ResolvedMetadata, String> {
    let server_url = Url::parse(input.server_url).map_err(|e| e.to_string())?;
    let cached = load_discovery(input.store, input.key_prefix, current.issuer.as_deref())
        .map_err(|e| e.to_string())?;
    let discovered = match cached {
        Some(cached) => cached,
        None => {
            let state = discover_server_info(input.http, &server_url, None)
                .await
                .map_err(|e| e.to_string())?;
            save_discovery(input.store, input.key_prefix, &state)
                .await
                .map_err(|e| e.to_string())?;
            state
        }
    };
    let resource = select_resource(&server_url, discovered.resource_metadata.as_ref())
        .map_err(|e| e.to_string())?;
    Ok(ResolvedMetadata {
        authorization_server: discovered.authorization_server_url,
        metadata: discovered.authorization_server_metadata,
        resource,
    })
}
