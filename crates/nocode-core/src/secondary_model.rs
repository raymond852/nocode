//! 工具的辅助模型端口实现：WebFetch 页面问答、ReadSessionContext 抽取和原生 WebSearch
//! 都跟随当前会话的模型，用最低思考档位，不带工具。

use std::sync::Arc;

use async_trait::async_trait;
use nocode_providers::catalog::ModelConfig;
use nocode_providers::{
    CompiledOptionMaps, CompletionRequest, Message, ModelClient, NativeWebSearch,
};
use nocode_tools::{SecondaryModel, WebSearchRequest, WebSearchResponse, WebSearchSource};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::model_step::{self, StepOutcome};

const WEB_SEARCH_MAX_OUTPUT_TOKENS: u32 = 4096;
const WEB_SEARCH_SYSTEM_PROMPT: &str = "You are an assistant for performing a web search tool use.";

pub(crate) struct ClientSecondaryModel {
    client: Arc<dyn ModelClient>,
    model: String,
    option_maps: Option<Arc<CompiledOptionMaps>>,
    /// 公开档位的最低项；档位顺序来自模型目录，不按名字推断。
    reasoning_level: Option<String>,
    max_output_limit: Option<u64>,
    supports_web_search: bool,
    /// 与主会话共享的 `modelStream.idleTimeoutMs`。
    idle_timeout_ms: u64,
}

impl ClientSecondaryModel {
    pub(crate) fn new(
        client: Arc<dyn ModelClient>,
        model: String,
        config: &ModelConfig,
        option_maps: Option<Arc<CompiledOptionMaps>>,
        idle_timeout_ms: u64,
    ) -> Self {
        Self {
            client,
            model,
            option_maps,
            reasoning_level: config.option_specs.reasoning_level.values.first().cloned(),
            max_output_limit: config.option_specs.max_output_tokens.max,
            supports_web_search: config.properties.supports_native_web_search,
            idle_timeout_ms,
        }
    }

    fn request(
        &self,
        system: Option<&str>,
        prompt: &str,
        max_output_tokens: u32,
    ) -> CompletionRequest {
        let limit = self
            .max_output_limit
            .map_or(u64::from(u32::MAX), |max| max.min(u64::from(u32::MAX)));
        CompletionRequest {
            model: self.model.clone(),
            system: system.map(str::to_string),
            messages: vec![Message::user_text(prompt)],
            max_tokens: max_output_tokens.min(limit as u32),
            option_maps: self.option_maps.clone(),
            reasoning_level: self.reasoning_level.clone(),
            ..Default::default()
        }
    }

    async fn generate(&self, request: CompletionRequest) -> Result<String, String> {
        // 没有接收端：重试通知之类的事件发送直接失败，不会阻塞。工具被取消时 future 直接丢弃
        let (tx, _) = mpsc::channel(1);
        let idle = model_step::stream_idle_timeout(self.idle_timeout_ms, 0);
        let cancel = CancellationToken::new();
        match model_step::run(&self.client, request, &cancel, &tx, idle, false, None).await {
            StepOutcome::Completed(reply) => Ok(reply.text()),
            StepOutcome::Interrupted(_) => Err("auxiliary model call was interrupted".to_string()),
            StepOutcome::Failed { error, .. } => Err(error.to_string()),
        }
    }
}

#[async_trait]
impl SecondaryModel for ClientSecondaryModel {
    async fn generate_text(&self, prompt: &str, max_output_tokens: u32) -> Result<String, String> {
        self.generate(self.request(None, prompt, max_output_tokens))
            .await
    }

    async fn generate_with_system(
        &self,
        system: &str,
        prompt: &str,
        max_output_tokens: u32,
    ) -> Result<String, String> {
        self.generate(self.request(Some(system), prompt, max_output_tokens))
            .await
    }

    fn supports_web_search(&self) -> bool {
        self.supports_web_search
    }

    async fn web_search(&self, request: WebSearchRequest) -> Result<WebSearchResponse, String> {
        let prompt = format!("Perform a web search for the query: {}", request.query);
        let completion = self.request(
            Some(WEB_SEARCH_SYSTEM_PROMPT),
            &prompt,
            WEB_SEARCH_MAX_OUTPUT_TOKENS,
        );
        let search = NativeWebSearch {
            allowed_domains: request.allowed_domains,
            blocked_domains: request.blocked_domains,
            max_uses: request.max_uses,
        };
        let result = self
            .client
            .native_web_search(&completion, &search)
            .await
            .map_err(|error| error.to_string())?;
        Ok(WebSearchResponse {
            summary: result.text,
            sources: result
                .sources
                .into_iter()
                .map(|source| WebSearchSource {
                    url: source.url,
                    title: source.title,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_providers::client::EventStream;
    use nocode_providers::{
        NativeWebSearchResult, NativeWebSearchSource, ProviderError, StopReason, StreamEvent, Usage,
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeClient {
        requests: Mutex<Vec<CompletionRequest>>,
        fail: bool,
    }

    #[async_trait]
    impl ModelClient for FakeClient {
        async fn stream(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError> {
            self.requests.lock().unwrap().push(req.clone());
            if self.fail {
                return Err(ProviderError::Provider {
                    code: None,
                    message: "boom".into(),
                });
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::MessageStart),
                Ok(StreamEvent::TextDelta("hello ".into())),
                Ok(StreamEvent::TextDelta("world".into())),
                Ok(StreamEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }),
            ])))
        }

        async fn native_web_search(
            &self,
            req: &CompletionRequest,
            search: &NativeWebSearch,
        ) -> Result<NativeWebSearchResult, ProviderError> {
            self.requests.lock().unwrap().push(req.clone());
            assert_eq!(search.max_uses, 8);
            assert_eq!(search.allowed_domains, ["a.test"]);
            Ok(NativeWebSearchResult {
                text: "found".into(),
                sources: vec![NativeWebSearchSource {
                    url: "https://a.test".into(),
                    title: None,
                }],
            })
        }
    }

    fn config(levels: &[&str], max: Option<u64>) -> ModelConfig {
        let mut config = ModelConfig::default();
        config.option_specs.reasoning_level.values = levels.iter().map(|l| l.to_string()).collect();
        config.option_specs.max_output_tokens.max = max;
        config.properties.supports_native_web_search = true;
        config
    }

    fn secondary(client: Arc<FakeClient>, config: &ModelConfig) -> ClientSecondaryModel {
        ClientSecondaryModel::new(
            client,
            "m".into(),
            config,
            None,
            model_step::STREAM_IDLE_TIMEOUT_MS,
        )
    }

    #[tokio::test]
    async fn text_generation_uses_the_lowest_level_and_caps_output() {
        let client = Arc::new(FakeClient::default());
        let model = secondary(client.clone(), &config(&["low", "high"], Some(100)));
        assert_eq!(
            model.generate_text("hi", 2048).await.unwrap(),
            "hello world"
        );
        assert_eq!(
            model.generate_with_system("sys", "hi", 50).await.unwrap(),
            "hello world"
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests[0].model, "m");
        assert_eq!(requests[0].reasoning_level.as_deref(), Some("low"));
        assert_eq!(requests[0].max_tokens, 100);
        assert!(requests[0].system.is_none());
        assert!(requests[0].tools.is_empty());
        assert_eq!(requests[1].max_tokens, 50);
        assert_eq!(requests[1].system.as_deref(), Some("sys"));
    }

    #[tokio::test]
    async fn provider_failures_are_reported() {
        let client = Arc::new(FakeClient {
            fail: true,
            ..Default::default()
        });
        let model = secondary(client, &config(&[], None));
        assert!(model
            .generate_text("hi", 10)
            .await
            .unwrap_err()
            .contains("boom"));
    }

    #[tokio::test]
    async fn web_search_goes_through_the_native_tool() {
        let client = Arc::new(FakeClient::default());
        let model = secondary(client.clone(), &config(&[], None));
        assert!(model.supports_web_search());
        let response = model
            .web_search(WebSearchRequest {
                query: "rust".into(),
                allowed_domains: vec!["a.test".into()],
                blocked_domains: vec![],
                max_uses: 8,
            })
            .await
            .unwrap();
        assert_eq!(response.summary, "found");
        assert_eq!(response.sources[0].url, "https://a.test");
        let requests = client.requests.lock().unwrap();
        assert_eq!(
            requests[0].system.as_deref(),
            Some(WEB_SEARCH_SYSTEM_PROMPT)
        );
        assert_eq!(requests[0].max_tokens, 4096);
        assert_eq!(
            requests[0].messages[0].text(),
            "Perform a web search for the query: rust"
        );
    }
}
