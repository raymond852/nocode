//! 凭据记录：canonical pair、legacy 镜像、discovery 缓存和进行中的授权。
//!
//! 键和值的形状都和原版一致。CLI 与桌面端各自升级、共享一个文件，所以新字段只能追加，
//! 未知版本只能忽略。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::super::McpError;
use super::flow::DiscoveryState;
use super::store::{now_ms, random_bytes, sha256_hex, to_hex, CredentialStore};

const CANONICAL_KEY: &str = "authorization_credentials";
const LEGACY_CLIENT_KEY: &str = "client_information";
const LEGACY_TOKENS_KEY: &str = "tokens";
const DISCOVERY_STATE_KEY: &str = "discovery_state";
const DISCOVERY_FETCHED_AT_KEY: &str = "discovery_state_fetched_at";
const PENDING_AUTHORIZATION_KEY: &str = "pending_authorization";
const CREDENTIALS_VERSION: i64 = 2;
const EXPIRY_SKEW_MS: f64 = 30_000.0;
const DISCOVERY_TTL_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

fn credential_key(prefix: &str, name: &str) -> String {
    format!("{prefix}:{name}")
}

fn str_field<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

/// 可用的一对凭据。`raw` 是 canonical 原文，条件删除时用它比较；只有 legacy 时为空。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CredentialPair {
    pub client_information: Option<Value>,
    pub expires_at: Option<f64>,
    pub generation: Option<String>,
    pub issuer: Option<String>,
    pub raw: Option<String>,
    pub tokens: Option<Value>,
}

impl CredentialPair {
    pub fn access_token(&self) -> Option<&str> {
        self.tokens
            .as_ref()
            .and_then(|tokens| str_field(tokens, "access_token"))
    }

    pub fn refresh_token(&self) -> Option<&str> {
        self.tokens
            .as_ref()
            .and_then(|tokens| str_field(tokens, "refresh_token"))
    }

    /// 没有 `expires_at` 一律算临期：算不出真实过期点时，宁可进锁试一次刷新。
    pub fn near_expiry(&self, now: i64) -> bool {
        self.expires_at
            .is_none_or(|expires_at| now as f64 >= expires_at - EXPIRY_SKEW_MS)
    }
}

fn is_supported_version(version: i64) -> bool {
    version == 1 || version == CREDENTIALS_VERSION
}

fn is_canonical(value: &Value) -> bool {
    let Some(version) = value.get("version").and_then(Value::as_i64) else {
        return false;
    };
    if !is_supported_version(version) {
        return false;
    }
    let published = str_field(value, "published_by").is_some_and(|text| !text.is_empty());
    let client = value
        .get("client_information")
        .filter(|client| client.is_object());
    let tokens = value.get("tokens").filter(|tokens| tokens.is_object());
    published
        && client.is_some_and(|client| str_field(client, "client_id").is_some())
        && tokens.is_some_and(|tokens| {
            str_field(tokens, "access_token").is_some() && str_field(tokens, "token_type").is_some()
        })
}

/// 旧记录没有 `generation`，用原文的稳定 hash 代替：内容变了就算换代。
fn resolve_generation(canonical: &Value, raw: &str) -> String {
    match str_field(canonical, "generation").filter(|text| !text.is_empty()) {
        Some(generation) => generation.to_string(),
        None => format!("legacy-{}", &sha256_hex(raw)[..32]),
    }
}

fn parse_json(raw: Option<&str>) -> Option<Value> {
    serde_json::from_str(raw?).ok()
}

/// 兼容窗口内的派生规则（对齐原版 `deriveCredentialPair`）：判断 legacy 的变化能否证明属于
/// 同一次授权，绝不猜测性地拼接认证资产。
pub fn derive_pair(
    canonical_raw: Option<&str>,
    legacy_client_raw: Option<&str>,
    legacy_tokens_raw: Option<&str>,
) -> Option<CredentialPair> {
    let canonical = parse_json(canonical_raw).filter(is_canonical);
    let legacy_client = parse_json(legacy_client_raw);
    let legacy_tokens = parse_json(legacy_tokens_raw);
    let legacy_pair = |client: Option<Value>, tokens: Option<Value>| CredentialPair {
        client_information: client,
        tokens,
        ..Default::default()
    };

    let (Some(canonical), Some(raw)) = (canonical, canonical_raw) else {
        if legacy_client.is_none() && legacy_tokens.is_none() {
            return None;
        }
        return Some(legacy_pair(legacy_client, legacy_tokens));
    };
    let canonical_client = canonical.get("client_information").cloned();
    let canonical_tokens = canonical.get("tokens").cloned();
    let snapshot = CredentialPair {
        client_information: canonical_client.clone(),
        expires_at: canonical.get("expires_at").and_then(Value::as_f64),
        generation: Some(resolve_generation(&canonical, raw)),
        issuer: str_field(&canonical, "issuer").map(str::to_string),
        raw: Some(raw.to_string()),
        tokens: canonical_tokens.clone(),
    };
    if canonical.get("version").and_then(Value::as_i64) == Some(1) {
        // v1 发布后会删 legacy 镜像，无镜像是稳态，不能按 v2 的规则判失效
        let adopt = legacy_tokens.is_some()
            && (legacy_client.is_none() || legacy_client == canonical_client);
        return Some(if adopt {
            legacy_pair(legacy_client.or(canonical_client), legacy_tokens)
        } else {
            snapshot
        });
    }
    if legacy_tokens.is_none() {
        // 旧 provider 让 token 失效后必须维持失效，不能从 canonical 复活
        return Some(legacy_pair(legacy_client, None));
    }
    if legacy_tokens == canonical_tokens {
        return Some(if legacy_client.is_some() {
            snapshot
        } else {
            legacy_pair(None, legacy_tokens)
        });
    }
    if legacy_client.is_some() && legacy_client == canonical_client {
        // client 没变：legacy token 是同一身份的旧 provider 刷新结果
        return Some(legacy_pair(legacy_client, legacy_tokens));
    }
    Some(legacy_pair(legacy_client, None))
}

pub fn load_pair(
    store: &CredentialStore,
    prefix: &str,
) -> Result<Option<CredentialPair>, McpError> {
    let canonical = credential_key(prefix, CANONICAL_KEY);
    let client = credential_key(prefix, LEGACY_CLIENT_KEY);
    let tokens = credential_key(prefix, LEGACY_TOKENS_KEY);
    let values = store.load_many(&[&canonical, &client, &tokens])?;
    Ok(derive_pair(
        values[0].as_deref(),
        values[1].as_deref(),
        values[2].as_deref(),
    ))
}

/// 只读 canonical 的代数，不做 legacy 推导；授权事务靠它观察换代。
pub fn load_generation(store: &CredentialStore, prefix: &str) -> Result<Option<String>, McpError> {
    let Some(raw) = store.load(&credential_key(prefix, CANONICAL_KEY))? else {
        return Ok(None);
    };
    Ok(parse_json(Some(&raw))
        .filter(is_canonical)
        .map(|canonical| resolve_generation(&canonical, &raw)))
}

/// 发布 canonical 和 legacy 镜像。三个键在同一个临界区内写入：分开写的话，最后留下的
/// client 和 token 可能来自不同事务。
pub async fn publish_credentials(
    store: &CredentialStore,
    prefix: &str,
    client: &Value,
    issuer: Option<&str>,
    published_by: &str,
    tokens: &Value,
) -> Result<String, McpError> {
    let obtained_at = now_ms();
    let generation = to_hex(&random_bytes::<16>());
    let mut canonical = Map::new();
    canonical.insert("client_information".to_string(), client.clone());
    if let Some(expires_in) = tokens.get("expires_in").and_then(Value::as_f64) {
        let expires_at = obtained_at as f64 + expires_in * 1000.0;
        canonical.insert("expires_at".to_string(), json!(expires_at.round() as i64));
    }
    canonical.insert("generation".to_string(), json!(generation));
    if let Some(issuer) = issuer {
        canonical.insert("issuer".to_string(), json!(issuer));
    }
    canonical.insert("obtained_at".to_string(), json!(obtained_at));
    canonical.insert("published_by".to_string(), json!(published_by));
    canonical.insert("tokens".to_string(), tokens.clone());
    canonical.insert("version".to_string(), json!(CREDENTIALS_VERSION));
    store
        .save_many(&[
            (
                credential_key(prefix, CANONICAL_KEY),
                Value::Object(canonical).to_string(),
            ),
            (
                credential_key(prefix, LEGACY_CLIENT_KEY),
                client.to_string(),
            ),
            (
                credential_key(prefix, LEGACY_TOKENS_KEY),
                tokens.to_string(),
            ),
        ])
        .await?;
    Ok(generation)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidationScope {
    /// 保留 legacy client 作为重新授权的种子。
    Tokens,
    /// `invalid_client`：client 和 token 整对丢弃。
    All,
}

/// canonical 仍等于 `expected_raw` 才失效；别的事务已发布新 pair 时整体放弃。
pub async fn invalidate_credentials(
    store: &CredentialStore,
    prefix: &str,
    expected_raw: &str,
    scope: InvalidationScope,
) -> Result<bool, McpError> {
    let canonical = credential_key(prefix, CANONICAL_KEY);
    let mut keys = vec![canonical.clone(), credential_key(prefix, LEGACY_TOKENS_KEY)];
    if scope == InvalidationScope::All {
        keys.push(credential_key(prefix, LEGACY_CLIENT_KEY));
    }
    store
        .delete_many_if_value(&canonical, expected_raw, &keys)
        .await
}

/// 时间戳单独存一个键，不包裹 `discovery_state`：未升级的 reader 读裸对象。
pub async fn save_discovery(
    store: &CredentialStore,
    prefix: &str,
    state: &DiscoveryState,
) -> Result<(), McpError> {
    let text = serde_json::to_string(state).map_err(|e| McpError::Authorization(e.to_string()))?;
    store
        .save_many(&[
            (credential_key(prefix, DISCOVERY_STATE_KEY), text),
            (
                credential_key(prefix, DISCOVERY_FETCHED_AT_KEY),
                now_ms().to_string(),
            ),
        ])
        .await
}

fn normalize_issuer(value: &str) -> &str {
    value.strip_suffix('/').unwrap_or(value)
}

pub fn issuers_match(left: &str, right: &str) -> bool {
    normalize_issuer(left) == normalize_issuer(right)
}

/// 未过期的 discovery 记录。缺时间戳或已过期都当没有，下次保存时自愈。
pub fn load_discovery(
    store: &CredentialStore,
    prefix: &str,
    expected_issuer: Option<&str>,
) -> Result<Option<DiscoveryState>, McpError> {
    let state_key = credential_key(prefix, DISCOVERY_STATE_KEY);
    let fetched_key = credential_key(prefix, DISCOVERY_FETCHED_AT_KEY);
    let values = store.load_many(&[&state_key, &fetched_key])?;
    let (Some(raw), Some(fetched_at)) = (&values[0], &values[1]) else {
        return Ok(None);
    };
    let Ok(fetched_at) = fetched_at.parse::<f64>() else {
        return Ok(None);
    };
    if now_ms() as f64 - fetched_at >= DISCOVERY_TTL_MS {
        return Ok(None);
    }
    let Ok(state) = serde_json::from_str::<DiscoveryState>(raw) else {
        return Ok(None);
    };
    if let Some(expected) = expected_issuer {
        // canonical 记录的 issuer 和缓存不一致：授权服务器换了，缓存作废
        let cached = state
            .authorization_server_metadata
            .as_ref()
            .and_then(|metadata| str_field(metadata, "issuer"))
            .unwrap_or(&state.authorization_server_url);
        if !issuers_match(cached, expected) {
            return Ok(None);
        }
    }
    Ok(Some(state))
}

/// 进行中的授权：让别的进程能把同一个授权地址展示出来。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAuthorization {
    pub attempt_id: String,
    pub authorization_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_generation: Option<String>,
    pub expires_at: i64,
    pub state: String,
}

pub async fn publish_pending(
    store: &CredentialStore,
    prefix: &str,
    record: &PendingAuthorization,
) -> Result<(), McpError> {
    let text = serde_json::to_string(record).map_err(|e| McpError::Authorization(e.to_string()))?;
    store
        .save(&credential_key(prefix, PENDING_AUTHORIZATION_KEY), &text)
        .await
}

/// 已过期视为不存在。
pub fn load_pending(
    store: &CredentialStore,
    prefix: &str,
) -> Result<Option<PendingAuthorization>, McpError> {
    let raw = store.load(&credential_key(prefix, PENDING_AUTHORIZATION_KEY))?;
    Ok(raw
        .and_then(|raw| serde_json::from_str::<PendingAuthorization>(&raw).ok())
        .filter(|record| record.expires_at > now_ms()))
}

/// 只删本次尝试发布的记录：旧 leader 收尾时不能抹掉新 leader 的授权地址。
pub async fn delete_pending_if_owned(
    store: &CredentialStore,
    prefix: &str,
    attempt_id: &str,
) -> Result<bool, McpError> {
    let key = credential_key(prefix, PENDING_AUTHORIZATION_KEY);
    let Some(raw) = store.load(&key)? else {
        return Ok(false);
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(parsed) if str_field(&parsed, "attempt_id") != Some(attempt_id) => Ok(false),
        _ => store.delete_if_value(&key, &raw).await,
    }
}

/// scope 并集，保持首次出现的顺序。
pub fn scope_union(scopes: &[Option<&str>]) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut union = Vec::new();
    for token in scopes
        .iter()
        .flatten()
        .flat_map(|scope| scope.split_whitespace())
    {
        if seen.insert(token) {
            union.push(token);
        }
    }
    (!union.is_empty()).then(|| union.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(dir: &tempfile::TempDir) -> CredentialStore {
        CredentialStore::new(dir.path().join("credentials.json"), "secret")
    }

    fn canonical(version: i64, tokens: Value) -> String {
        json!({
            "client_information": {"client_id": "c"},
            "generation": "g1",
            "published_by": "p",
            "tokens": tokens,
            "version": version,
        })
        .to_string()
    }

    fn tokens(access: &str) -> Value {
        json!({"access_token": access, "token_type": "bearer"})
    }

    #[tokio::test]
    async fn publish_writes_the_canonical_pair_and_both_mirrors() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let mut issued = tokens("a");
        issued["expires_in"] = json!(3600);
        issued["refresh_token"] = json!("r");
        let client = json!({"client_id": "c"});
        let generation =
            publish_credentials(&store, "p", &client, Some("https://as"), "tx", &issued)
                .await
                .unwrap();

        let pair = load_pair(&store, "p").unwrap().unwrap();
        assert_eq!(pair.generation.as_deref(), Some(generation.as_str()));
        assert_eq!(pair.issuer.as_deref(), Some("https://as"));
        assert_eq!(pair.access_token(), Some("a"));
        assert_eq!(pair.refresh_token(), Some("r"));
        assert!(!pair.near_expiry(now_ms()));
        assert_eq!(load_generation(&store, "p").unwrap(), Some(generation));

        let raw: Value = serde_json::from_str(pair.raw.as_deref().unwrap()).unwrap();
        assert_eq!(raw["version"], 2);
        assert_eq!(raw["published_by"], "tx");
        let expected = raw["obtained_at"].as_i64().unwrap() + 3_600_000;
        assert_eq!(raw["expires_at"].as_i64(), Some(expected));
        assert_eq!(
            store.load("p:client_information").unwrap().unwrap(),
            client.to_string()
        );
    }

    #[test]
    fn expiry_uses_a_thirty_second_skew_and_treats_unknown_as_near() {
        let pair = |expires_at| CredentialPair {
            expires_at,
            ..Default::default()
        };
        assert!(pair(None).near_expiry(0));
        assert!(pair(Some(30_000.0)).near_expiry(0));
        assert!(!pair(Some(30_001.0)).near_expiry(0));
    }

    #[test]
    fn v2_keeps_the_pair_only_while_the_mirrors_agree() {
        let raw = canonical(2, tokens("a"));
        let client = json!({"client_id": "c"}).to_string();
        let same = tokens("a").to_string();

        let pair = derive_pair(Some(&raw), Some(&client), Some(&same)).unwrap();
        assert_eq!(pair.raw.as_deref(), Some(raw.as_str()));
        assert_eq!(pair.generation.as_deref(), Some("g1"));

        // 镜像 token 被删：旧 provider 已让它失效，不能复活
        let revoked = derive_pair(Some(&raw), Some(&client), None).unwrap();
        assert_eq!(revoked.tokens, None);
        assert_eq!(revoked.client_information, Some(json!({"client_id": "c"})));

        // 同一 client 的新 token：采用 legacy
        let newer = tokens("b").to_string();
        let refreshed = derive_pair(Some(&raw), Some(&client), Some(&newer)).unwrap();
        assert_eq!(refreshed.access_token(), Some("b"));
        assert_eq!(refreshed.raw, None);

        // client 和 token 都变了：无法证明同源，不拼接
        let other = json!({"client_id": "other"}).to_string();
        let mixed = derive_pair(Some(&raw), Some(&other), Some(&newer)).unwrap();
        assert_eq!(mixed.tokens, None);
        assert_eq!(
            mixed.client_information,
            Some(json!({"client_id": "other"}))
        );
    }

    #[test]
    fn v1_stays_valid_without_mirrors_and_adopts_matching_legacy_tokens() {
        let raw = canonical(1, tokens("a"));
        assert_eq!(
            derive_pair(Some(&raw), None, None).unwrap().access_token(),
            Some("a")
        );
        let newer = tokens("b").to_string();
        assert_eq!(
            derive_pair(Some(&raw), None, Some(&newer))
                .unwrap()
                .access_token(),
            Some("b")
        );
    }

    #[test]
    fn unknown_versions_fall_back_to_legacy_and_records_without_a_generation_get_a_stable_one() {
        let unknown = canonical(3, tokens("a"));
        assert_eq!(derive_pair(Some(&unknown), None, None), None);
        let legacy = tokens("b").to_string();
        assert_eq!(
            derive_pair(Some(&unknown), None, Some(&legacy))
                .unwrap()
                .access_token(),
            Some("b")
        );

        let old = json!({
            "client_information": {"client_id": "c"},
            "published_by": "p",
            "tokens": tokens("a"),
            "version": 2,
        })
        .to_string();
        let client = json!({"client_id": "c"}).to_string();
        let same = tokens("a").to_string();
        let pair = derive_pair(Some(&old), Some(&client), Some(&same)).unwrap();
        assert_eq!(
            pair.generation,
            Some(format!("legacy-{}", &sha256_hex(&old)[..32]))
        );
    }

    #[tokio::test]
    async fn invalidation_spares_a_newer_pair_and_keeps_the_client_seed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let client = json!({"client_id": "c"});
        publish_credentials(&store, "p", &client, None, "tx", &tokens("a"))
            .await
            .unwrap();
        let stale = load_pair(&store, "p").unwrap().unwrap().raw.unwrap();
        publish_credentials(&store, "p", &client, None, "tx", &tokens("b"))
            .await
            .unwrap();

        assert!(
            !invalidate_credentials(&store, "p", &stale, InvalidationScope::All)
                .await
                .unwrap()
        );
        assert_eq!(
            load_pair(&store, "p").unwrap().unwrap().access_token(),
            Some("b")
        );

        let current = load_pair(&store, "p").unwrap().unwrap().raw.unwrap();
        assert!(
            invalidate_credentials(&store, "p", &current, InvalidationScope::Tokens)
                .await
                .unwrap()
        );
        let seed = load_pair(&store, "p").unwrap().unwrap();
        assert_eq!(seed.tokens, None);
        assert_eq!(seed.client_information, Some(client));
    }

    #[tokio::test]
    async fn discovery_cache_expires_and_rejects_a_changed_issuer() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let state = DiscoveryState {
            authorization_server_url: "https://as.example/".to_string(),
            authorization_server_metadata: Some(json!({"issuer": "https://as.example"})),
            ..Default::default()
        };
        assert_eq!(load_discovery(&store, "p", None).unwrap(), None);
        save_discovery(&store, "p", &state).await.unwrap();
        assert_eq!(
            load_discovery(&store, "p", None).unwrap(),
            Some(state.clone())
        );
        assert!(load_discovery(&store, "p", Some("https://as.example/"))
            .unwrap()
            .is_some());
        assert_eq!(
            load_discovery(&store, "p", Some("https://other")).unwrap(),
            None
        );

        // 原版格式：裸对象，时间戳在单独的键
        let raw = store.load("p:discovery_state").unwrap().unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["authorizationServerUrl"], "https://as.example/");

        let stale = (now_ms() as f64 - DISCOVERY_TTL_MS).to_string();
        store
            .save("p:discovery_state_fetched_at", &stale)
            .await
            .unwrap();
        assert_eq!(load_discovery(&store, "p", None).unwrap(), None);
    }

    #[tokio::test]
    async fn pending_records_expire_and_are_only_deleted_by_their_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let record = PendingAuthorization {
            attempt_id: "a".to_string(),
            authorization_url: "https://as/authorize".to_string(),
            baseline_generation: None,
            expires_at: now_ms() + 60_000,
            state: "s".to_string(),
        };
        publish_pending(&store, "p", &record).await.unwrap();
        assert_eq!(load_pending(&store, "p").unwrap().unwrap().attempt_id, "a");
        assert!(!delete_pending_if_owned(&store, "p", "other").await.unwrap());
        assert!(delete_pending_if_owned(&store, "p", "a").await.unwrap());
        assert!(load_pending(&store, "p").unwrap().is_none());

        let expired = PendingAuthorization {
            expires_at: now_ms() - 1,
            ..record
        };
        publish_pending(&store, "p", &expired).await.unwrap();
        assert!(load_pending(&store, "p").unwrap().is_none());
    }

    #[test]
    fn scope_union_deduplicates_in_first_seen_order() {
        assert_eq!(
            scope_union(&[Some("read write"), None, Some("write  admin")]).as_deref(),
            Some("read write admin")
        );
        assert_eq!(scope_union(&[None, Some(" ")]), None);
    }
}
