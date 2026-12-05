//! 统一 `ModelClient` trait 与工厂：核心运行时只面向该 trait。

use async_trait::async_trait;
use futures::Stream;
use std::pin::Pin;

use crate::anthropic::AnthropicProvider;
use crate::config::{ProviderKind, ResolvedProvider};
use crate::error::ProviderError;
use crate::network::NetworkConfig;
use crate::openai::OpenAiProvider;
use crate::responses::ResponsesProvider;
use crate::types::{CompletionRequest, StreamEvent};

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

/// provider 原生网页搜索的参数；提示词与模型选项在 [`CompletionRequest`] 里。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeWebSearch {
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub max_uses: u32,
}

/// 搜索结果里的一条来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeWebSearchSource {
    pub url: String,
    pub title: Option<String>,
}

/// 一次原生搜索的产出。部分网关不下发结构化结果，来源只在 `text` 的 markdown 里。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeWebSearchResult {
    pub text: String,
    pub sources: Vec<NativeWebSearchSource>,
}

fn unsupported_web_search(kind: &str) -> ProviderError {
    ProviderError::Provider {
        code: None,
        message: format!("Provider API kind {kind} does not encode provider-native WebSearch"),
    }
}

#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn stream(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError>;

    /// provider 原生网页搜索。这个内置工具只有 Anthropic Messages 协议能编码。
    async fn native_web_search(
        &self,
        _req: &CompletionRequest,
        _search: &NativeWebSearch,
    ) -> Result<NativeWebSearchResult, ProviderError> {
        Err(unsupported_web_search("unknown"))
    }

    /// 一次性返回的非流式请求（辅助模型调用、压缩摘要的回退）。整段回复按流事件交付，
    /// 调用方不用区分两条路径；没有非流式实现的客户端退回流式。
    async fn generate(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError> {
        self.stream(req).await
    }
}

#[async_trait]
impl ModelClient for AnthropicProvider {
    async fn stream(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError> {
        AnthropicProvider::stream(self, req).await
    }

    async fn generate(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError> {
        AnthropicProvider::generate(self, req).await
    }

    async fn native_web_search(
        &self,
        req: &CompletionRequest,
        search: &NativeWebSearch,
    ) -> Result<NativeWebSearchResult, ProviderError> {
        AnthropicProvider::native_web_search(self, req, search).await
    }
}

macro_rules! impl_openai_client {
    ($provider:ty, $kind:literal) => {
        #[async_trait]
        impl ModelClient for $provider {
            async fn stream(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError> {
                <$provider>::stream(self, req).await
            }

            async fn generate(
                &self,
                req: &CompletionRequest,
            ) -> Result<EventStream, ProviderError> {
                <$provider>::generate(self, req).await
            }

            async fn native_web_search(
                &self,
                _req: &CompletionRequest,
                _search: &NativeWebSearch,
            ) -> Result<NativeWebSearchResult, ProviderError> {
                Err(unsupported_web_search($kind))
            }
        }
    };
}

impl_openai_client!(OpenAiProvider, "openai-compatible");
impl_openai_client!(ResponsesProvider, "openai");

/// 构造 provider 时才知道的请求形状与出口配置。
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    pub network: NetworkConfig,
    /// 模型只接受 `#/$defs/...` 的本地 schema 引用（K3）。
    pub requires_mfjs_tool_schema: bool,
    pub supports_json_schema_output: bool,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            network: NetworkConfig::default(),
            requires_mfjs_tool_schema: false,
            supports_json_schema_output: true,
        }
    }
}

impl ProviderSettings {
    pub fn from_resolved(resolved: &ResolvedProvider) -> Self {
        let properties = &resolved.model_config.properties;
        Self {
            network: resolved.network.clone(),
            requires_mfjs_tool_schema: properties.requires_mfjs_tool_schema,
            supports_json_schema_output: properties.supports_json_schema_output,
        }
    }

    /// 结构化输出要求模型支持；不支持时请求前就拒绝。
    pub(crate) fn check_request(&self, req: &CompletionRequest) -> Result<(), ProviderError> {
        if req.response_json_schema.is_some() && !self.supports_json_schema_output {
            return Err(ProviderError::InvalidOption(
                "Model does not support structured output".to_string(),
            ));
        }
        Ok(())
    }
}

/// 按 [`ResolvedProvider`] 实例化客户端。
pub fn build_client(resolved: &ResolvedProvider) -> std::sync::Arc<dyn ModelClient> {
    let settings = ProviderSettings::from_resolved(resolved);
    let headers = resolved.headers.clone();
    let api_key = resolved.api_key.clone();
    let base_url = resolved.base_url.clone();
    match resolved.kind {
        ProviderKind::Anthropic => std::sync::Arc::new(AnthropicProvider::with_settings(
            api_key, base_url, headers, settings,
        )),
        ProviderKind::OpenAiCompatible => std::sync::Arc::new(OpenAiProvider::with_settings(
            api_key, base_url, headers, settings,
        )),
        ProviderKind::OpenAiResponses => std::sync::Arc::new(ResponsesProvider::with_settings(
            api_key, base_url, headers, settings,
        )),
    }
}
