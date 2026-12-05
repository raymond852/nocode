//! NoCode Rust coding agent — LLM 提供商客户端。
//!
//! 对应原 `apps/zcode-cli/packages/adapters/src/model/`（原用 Vercel AI SDK），
//! 重写版直接手写 HTTP + SSE。仅支持 API Key，无任何 OAuth 流程（原远程登录
//! 相关的 token/refresh 全部砍掉）。
//!
//! - [`anthropic::AnthropicProvider`]：Anthropic Messages API
//! - [`openai::OpenAiProvider`]：OpenAI Chat Completions，`base_url` 覆盖即
//!   OpenAI-compatible（GLM / bigmodel / DeepSeek / Ollama / vLLM 等）
//! - [`responses::ResponsesProvider`]：OpenAI Responses API
//! - [`catalog::Catalog`]：内置 Provider 模板与模型规则目录

pub mod anthropic;
pub mod attribution;
mod builtin_tools;
pub mod business;
pub mod catalog;
pub mod client;
pub mod config;
pub mod error;
pub mod network;
pub mod openai;
pub mod option_map;
pub mod responses;
pub mod retry;
pub mod sse;
pub mod tool_schema;
pub mod types;

pub use catalog::{ApiType, Catalog, ModelConfig, ProviderTemplate};
pub use client::{
    build_client, ModelClient, NativeWebSearch, NativeWebSearchResult, NativeWebSearchSource,
    ProviderSettings,
};
pub use config::ProviderRegistry;
pub use error::{FailureDetails, FailureKind, FailureReason, ProviderError};
pub use network::NetworkConfig;
pub use option_map::CompiledOptionMaps;
pub use retry::{RetryNotice, RetryPolicy};
pub use types::{
    attachment_placeholder, message_source, tool_names_by_id, CompletionRequest, ContentBlock,
    ImageData, Message, MessageMeta, Role, StopReason, StreamEvent, SystemBlock, ToolDefinition,
    Usage,
};
