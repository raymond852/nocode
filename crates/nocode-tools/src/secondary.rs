//! 辅助模型端口。工具层不依赖模型客户端：WebFetch 的页面问答和 WebSearch 的原生搜索
//! 都经这个 trait 走当前会话的模型，由 `nocode-core` 实现并挂到 [`crate::ToolContext::secondary`]。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// 原生搜索参数（`web_search` 服务端工具）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchRequest {
    pub query: String,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub max_uses: u32,
}

/// 一个来源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchSource {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// 搜索的原始产出。`summary` 是模型文本，`sources` 是 provider 给的引用，顺序已按返回顺序。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchResponse {
    pub summary: String,
    pub sources: Vec<WebSearchSource>,
}

#[async_trait]
pub trait SecondaryModel: Send + Sync {
    /// 单轮无工具的文本生成，`max_output_tokens` 为上限。
    async fn generate_text(&self, prompt: &str, max_output_tokens: u32) -> Result<String, String>;

    /// 带 system 提示的文本生成。默认并进同一条提示，端口实现按模型协议分开发送。
    async fn generate_with_system(
        &self,
        system: &str,
        prompt: &str,
        max_output_tokens: u32,
    ) -> Result<String, String> {
        self.generate_text(&format!("{system}\n\n{prompt}"), max_output_tokens)
            .await
    }

    /// 当前模型是否支持 provider 原生搜索；不支持时 WebSearch 不进入工具目录。
    fn supports_web_search(&self) -> bool {
        false
    }

    /// 原生搜索。
    async fn web_search(&self, _request: WebSearchRequest) -> Result<WebSearchResponse, String> {
        Err("Current model does not support native WebSearch".to_string())
    }
}
