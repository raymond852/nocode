//! 对上层暴露的凭据接线：让 `nocode-providers` 能读到加密存储里的 provider Key。

use std::sync::Arc;

use crate::mcp::oauth::CredentialStore;

/// 每次按当前数据目录新建：测试与多实例会改进程级 env，不能缓存路径。
fn store() -> CredentialStore {
    CredentialStore::for_user()
}

/// 安装 provider 凭据解析器。进程内只装一次；之后 `ProviderRegistry::load()`
/// 会把 `<数据根>/v2/credentials.json` 里的 `provider/<name>` 当作 Key 兜底。
pub fn install_provider_secret_resolver() {
    nocode_providers::config::install_secret_resolver(Arc::new(|key: &str| {
        match store().load(key) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("read provider credential `{key}` failed: {error}");
                None
            }
        }
    }));
}

/// 保存 provider Key 到加密存储。
pub async fn save_provider_key(provider: &str, key: &str) -> Result<(), String> {
    store()
        .save(&format!("provider/{provider}"), key)
        .await
        .map_err(|error| error.to_string())
}

/// 读取加密存储里的 provider Key。
pub fn provider_key(provider: &str) -> Option<String> {
    store().load(&format!("provider/{provider}")).ok().flatten()
}

/// 删除加密存储里的 provider Key（值不变时不报错）。
pub async fn delete_provider_key(provider: &str) -> Result<bool, String> {
    let Some(current) = provider_key(provider) else {
        return Ok(false);
    };
    store()
        .delete_if_value(&format!("provider/{provider}"), &current)
        .await
        .map_err(|error| error.to_string())
}
