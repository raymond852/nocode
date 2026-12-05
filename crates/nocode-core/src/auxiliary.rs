//! 辅助模型调用（标题、记忆）的公共形状：最低思考档位 + 受限输出，不带工具。

use std::sync::Arc;

use nocode_providers::catalog::ModelConfig;
use nocode_providers::{CompletionRequest, ModelClient};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::AgentConfig;
use crate::model_step::{self, ModelReply, StepOutcome};
use crate::usage_store::UsageMeter;

const AUXILIARY_MAX_OUTPUT_TOKENS: u64 = 5_000;

/// 辅助调用的模型选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuxiliaryOptions {
    pub reasoning_level: Option<String>,
    pub max_output_tokens: u32,
}

impl Default for AuxiliaryOptions {
    fn default() -> Self {
        Self {
            reasoning_level: None,
            max_output_tokens: AUXILIARY_MAX_OUTPUT_TOKENS as u32,
        }
    }
}

impl AuxiliaryOptions {
    /// 公开档位的最低项；档位顺序来自模型目录，不按名字推断。
    pub fn for_model(config: &ModelConfig) -> Self {
        let limit = config.option_specs.max_output_tokens.max;
        let max = limit.map_or(AUXILIARY_MAX_OUTPUT_TOKENS, |m| {
            m.min(AUXILIARY_MAX_OUTPUT_TOKENS)
        });
        Self {
            reasoning_level: config.option_specs.reasoning_level.values.first().cloned(),
            max_output_tokens: max as u32,
        }
    }
}

impl AgentConfig {
    /// 辅助请求的骨架：跟随当前模型，system 与消息由调用方填。
    pub(crate) fn auxiliary_request(&self, session_id: &str) -> CompletionRequest {
        CompletionRequest {
            model: self.model.clone(),
            max_tokens: self.auxiliary.max_output_tokens,
            session_id: Some(session_id.to_string()),
            option_maps: self.option_maps.clone(),
            reasoning_level: self.auxiliary.reasoning_level.clone(),
            ..Default::default()
        }
    }

    /// 本次模型请求的用量计时；没配置用量目录时不记录。
    pub(crate) fn usage_meter(&self, session_id: &str, query_source: &str) -> Option<UsageMeter> {
        let store = self.usage.clone()?;
        Some(UsageMeter::start(store, session_id, query_source))
    }
}

/// 跑一次不进界面的模型调用。
pub(crate) async fn generate(
    client: &Arc<dyn ModelClient>,
    request: CompletionRequest,
    stream_idle_timeout_ms: u64,
    cancel: &CancellationToken,
    meter: Option<UsageMeter>,
) -> Result<ModelReply, String> {
    // 没有接收端：重试通知之类的事件发送直接失败，不会阻塞
    let (tx, _) = mpsc::channel(1);
    let idle = model_step::stream_idle_timeout(stream_idle_timeout_ms, 0);
    match model_step::run_generate(client, request, cancel, &tx, idle, meter).await {
        StepOutcome::Completed(reply) => Ok(reply),
        StepOutcome::Interrupted(_) => Err("auxiliary model call was interrupted".into()),
        StepOutcome::Failed { error, .. } => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_providers::catalog::{EnumOptionSpec, LimitOptionSpec, ModelOptionSpecs};

    fn model(levels: &[&str], max: Option<u64>) -> ModelConfig {
        ModelConfig {
            option_specs: ModelOptionSpecs {
                reasoning_level: EnumOptionSpec {
                    values: levels.iter().map(|l| l.to_string()).collect(),
                    ..Default::default()
                },
                max_output_tokens: LimitOptionSpec {
                    max,
                    ..Default::default()
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn auxiliary_calls_use_the_lowest_level_and_a_capped_output() {
        let options = AuxiliaryOptions::for_model(&model(&["low", "medium", "high"], Some(64_000)));
        assert_eq!(options.reasoning_level.as_deref(), Some("low"));
        assert_eq!(options.max_output_tokens, 5_000);
    }

    #[test]
    fn a_small_model_limit_wins_over_the_auxiliary_cap() {
        let options = AuxiliaryOptions::for_model(&model(&[], Some(1_024)));
        assert_eq!(options.reasoning_level, None);
        assert_eq!(options.max_output_tokens, 1_024);
    }

    #[test]
    fn a_model_without_a_limit_gets_the_auxiliary_cap() {
        assert_eq!(
            AuxiliaryOptions::for_model(&model(&[], None)).max_output_tokens,
            5_000
        );
    }
}
