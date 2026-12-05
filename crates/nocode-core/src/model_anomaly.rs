//! 模型异常守卫：同一调用连续重复、或本轮工具调用过多时，往历史写一条提醒。
//!
//! 对应原 `core/src/runtime/helpers/model-anomaly.ts` 与 `methods/turn-tool-warnings.ts`。
//! 文案保持与原版一致。原版的 `model_anomaly_warning` 事件没有前端消费，这里只记日志。

use serde::Deserialize;
use serde_json::Value;

use crate::model_step::PendingCall;

const DEFAULT_REPEATED_TOOL_CALL_THRESHOLD: u32 = 3;
const DEFAULT_MAX_WARNINGS_PER_TURN: u32 = 3;

/// 用户配置的 `modelAnomalyGuard` 节点。
///
/// 阈值为 0 表示关闭该项检查；`toolCallWarningThreshold` 默认不设，即不查调用总量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelAnomalyGuardConfig {
    pub tool_call_warning_threshold: Option<u32>,
    pub repeated_tool_call_warning_threshold: Option<u32>,
    pub max_budget_warnings_per_turn: Option<u32>,
}

impl ModelAnomalyGuardConfig {
    fn repeated_threshold(&self) -> u32 {
        self.repeated_tool_call_warning_threshold
            .unwrap_or(DEFAULT_REPEATED_TOOL_CALL_THRESHOLD)
    }

    fn max_warnings(&self) -> u32 {
        self.max_budget_warnings_per_turn
            .unwrap_or(DEFAULT_MAX_WARNINGS_PER_TURN)
    }
}

/// 一轮内的守卫状态。两类提醒共用一个上限。
#[derive(Debug, Default)]
pub(crate) struct AnomalyState {
    warnings_injected: u32,
    repeated_signature: Option<String>,
    repeated_streak: u32,
}

impl AnomalyState {
    /// 一批工具调用之后检查，返回要写进历史的提醒正文：总量在前，重复在后。
    /// `total_calls` 已含这一批。
    pub(crate) fn check(
        &mut self,
        config: &ModelAnomalyGuardConfig,
        total_calls: u32,
        calls: &[PendingCall],
    ) -> Vec<String> {
        let mut reminders: Vec<String> = self
            .check_budget(config, total_calls, calls.len() as u32)
            .into_iter()
            .collect();
        reminders.extend(
            calls
                .iter()
                .filter_map(|call| self.check_repeated(config, call)),
        );
        reminders
    }

    /// 引导送达后模型有了新信息，重复计数从头开始。
    pub(crate) fn reset_streak(&mut self) {
        self.repeated_signature = None;
        self.repeated_streak = 0;
    }

    fn check_budget(
        &mut self,
        config: &ModelAnomalyGuardConfig,
        total_calls: u32,
        new_calls: u32,
    ) -> Option<String> {
        let threshold = config
            .tool_call_warning_threshold
            .filter(|threshold| *threshold > 0)?;
        // 只在越过阈值的那一批触发一次
        if total_calls.saturating_sub(new_calls) >= threshold || total_calls < threshold {
            return None;
        }
        let injected = self.claim_warning(config);
        tracing::warn!(
            "model anomaly tool_call_budget: {total_calls} calls, threshold {threshold}, injected {injected}"
        );
        injected.then(|| tool_call_budget_reminder(total_calls))
    }

    fn check_repeated(
        &mut self,
        config: &ModelAnomalyGuardConfig,
        call: &PendingCall,
    ) -> Option<String> {
        let threshold = config.repeated_threshold();
        if threshold == 0 {
            return None;
        }
        let signature = call_signature(&call.name, &call.input);
        if self.repeated_signature.as_deref() == Some(signature.as_str()) {
            self.repeated_streak += 1;
        } else {
            self.repeated_signature = Some(signature);
            self.repeated_streak = 1;
        }
        // 只在正好达到阈值时触发，同一串重复不会反复提醒
        if self.repeated_streak != threshold {
            return None;
        }
        let injected = self.claim_warning(config);
        tracing::warn!(
            "model anomaly repeated_tool_call: {} ({}) {} times, injected {injected}",
            call.name,
            call.id,
            self.repeated_streak,
        );
        injected.then(|| repeated_tool_call_reminder(&call.name, self.repeated_streak))
    }

    /// 占一个提醒名额。用完后只记日志，不再写历史。
    fn claim_warning(&mut self, config: &ModelAnomalyGuardConfig) -> bool {
        let injected = self.warnings_injected < config.max_warnings();
        if injected {
            self.warnings_injected += 1;
        }
        injected
    }
}

fn repeated_tool_call_reminder(tool_name: &str, observed_count: u32) -> String {
    format!(
        "You have called {tool_name} with the same input {observed_count} times in a row.\n\
         Do not repeat the exact same tool call again unless the user explicitly asked you to retry it unchanged.\n\
         Use the existing result to take a different next step, explain the blocker, or ask the user for guidance."
    )
}

fn tool_call_budget_reminder(observed_count: u32) -> String {
    format!(
        "This turn has already made {observed_count} tool calls.\n\
         Do not keep calling tools reflexively. Use the gathered results to choose a different next step, summarize the blocker, or ask the user for guidance if you are stuck."
    )
}

/// 调用签名：工具名加键排序后的入参，键序不同算同一次调用。
fn call_signature(tool_name: &str, input: &Value) -> String {
    let mut signature = Value::from(tool_name).to_string();
    signature.push(':');
    write_stable_json(input, &mut signature);
    signature
}

fn write_stable_json(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_stable_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(key.as_str()).to_string());
                out.push(':');
                write_stable_json(&map[key], out);
            }
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str, name: &str, input: Value) -> PendingCall {
        PendingCall {
            id: id.into(),
            name: name.into(),
            input,
            input_error: None,
        }
    }

    /// 逐批跑检查，返回每批写入的提醒条数。
    fn run_batches(
        config: &ModelAnomalyGuardConfig,
        state: &mut AnomalyState,
        batches: &[Vec<PendingCall>],
    ) -> Vec<usize> {
        let mut total = 0;
        batches
            .iter()
            .map(|batch| {
                total += batch.len() as u32;
                state.check(config, total, batch).len()
            })
            .collect()
    }

    fn same_call_batches(count: usize) -> Vec<Vec<PendingCall>> {
        (0..count)
            .map(|index| {
                vec![call(
                    &format!("t{index}"),
                    "Read",
                    json!({"file_path": "a"}),
                )]
            })
            .collect()
    }

    #[test]
    fn the_config_uses_the_original_keys() {
        let config: ModelAnomalyGuardConfig = serde_json::from_value(json!({
            "toolCallWarningThreshold": 40,
            "repeatedToolCallWarningThreshold": 5,
            "maxBudgetWarningsPerTurn": 0,
            "unknown": true,
        }))
        .unwrap();
        assert_eq!(config.tool_call_warning_threshold, Some(40));
        assert_eq!(config.repeated_threshold(), 5);
        assert_eq!(config.max_warnings(), 0);
        let defaults = ModelAnomalyGuardConfig::default();
        assert_eq!(defaults.tool_call_warning_threshold, None);
        assert_eq!(defaults.repeated_threshold(), 3);
        assert_eq!(defaults.max_warnings(), 3);
    }

    #[test]
    fn a_negative_threshold_is_not_a_valid_config() {
        let parsed: Result<ModelAnomalyGuardConfig, _> =
            serde_json::from_value(json!({"repeatedToolCallWarningThreshold": -1}));
        assert!(parsed.is_err());
    }

    #[test]
    fn fires_once_exactly_at_the_threshold() {
        let config = ModelAnomalyGuardConfig::default();
        let mut state = AnomalyState::default();
        let fired = run_batches(&config, &mut state, &same_call_batches(7));
        assert_eq!(fired, [0, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn the_reminder_text_matches_the_original() {
        let config = ModelAnomalyGuardConfig::default();
        let mut state = AnomalyState::default();
        let calls = vec![
            call("a", "Grep", json!({"pattern": "x"})),
            call("b", "Grep", json!({"pattern": "x"})),
            call("c", "Grep", json!({"pattern": "x"})),
        ];
        let reminders = state.check(&config, 3, &calls);
        assert_eq!(
            reminders,
            ["You have called Grep with the same input 3 times in a row.\n\
              Do not repeat the exact same tool call again unless the user explicitly asked you to retry it unchanged.\n\
              Use the existing result to take a different next step, explain the blocker, or ask the user for guidance."]
        );

        let config = ModelAnomalyGuardConfig {
            tool_call_warning_threshold: Some(3),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        let reminders = state.check(&config, 3, &calls[..1]);
        assert_eq!(
            reminders,
            ["This turn has already made 3 tool calls.\n\
              Do not keep calling tools reflexively. Use the gathered results to choose a different next step, summarize the blocker, or ask the user for guidance if you are stuck."]
        );
    }

    #[test]
    fn key_order_does_not_change_the_signature() {
        let left: Value =
            serde_json::from_str(r#"{"a":1,"b":{"x":[{"p":1,"q":2}],"y":null}}"#).unwrap();
        let right: Value =
            serde_json::from_str(r#"{"b":{"y":null,"x":[{"q":2,"p":1}]},"a":1}"#).unwrap();
        assert_eq!(
            call_signature("Read", &left),
            call_signature("Read", &right)
        );
        assert_eq!(
            call_signature("Read", &left),
            r#""Read":{"a":1,"b":{"x":[{"p":1,"q":2}],"y":null}}"#
        );
    }

    #[test]
    fn array_order_tool_name_and_value_type_all_matter() {
        assert_ne!(
            call_signature("Read", &json!([1, 2])),
            call_signature("Read", &json!([2, 1]))
        );
        assert_ne!(
            call_signature("Read", &json!({})),
            call_signature("Grep", &json!({}))
        );
        assert_ne!(
            call_signature("Read", &json!({"a": 1})),
            call_signature("Read", &json!({"a": "1"}))
        );
    }

    #[test]
    fn a_different_call_restarts_the_streak() {
        let config = ModelAnomalyGuardConfig::default();
        let mut state = AnomalyState::default();
        let batches = [
            vec![call("1", "Read", json!({"file_path": "a"}))],
            vec![call("2", "Read", json!({"file_path": "a"}))],
            vec![call("3", "Read", json!({"file_path": "b"}))],
            vec![call("4", "Read", json!({"file_path": "b"}))],
            vec![call("5", "Glob", json!({"file_path": "b"}))],
            vec![call("6", "Read", json!({"file_path": "b"}))],
        ];
        assert_eq!(run_batches(&config, &mut state, &batches), [0; 6]);
    }

    #[test]
    fn calls_in_one_batch_count_towards_the_streak() {
        let config = ModelAnomalyGuardConfig::default();
        let mut state = AnomalyState::default();
        let batch: Vec<PendingCall> = (0..3)
            .map(|index| call(&format!("t{index}"), "Read", json!({"file_path": "a"})))
            .collect();
        assert_eq!(state.check(&config, 3, &batch).len(), 1);
    }

    #[test]
    fn two_streaks_in_one_batch_warn_separately() {
        let config = ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(1),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        let batch = [call("1", "Read", json!({})), call("2", "Grep", json!({}))];
        let reminders = state.check(&config, 2, &batch);
        assert!(reminders[0].contains("called Read"));
        assert!(reminders[1].contains("called Grep"));
    }

    #[test]
    fn warnings_stop_at_the_turn_cap_but_streaks_keep_counting() {
        let config = ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(1),
            max_budget_warnings_per_turn: Some(2),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        let batches: Vec<Vec<PendingCall>> = (0..4)
            .map(|index| vec![call(&format!("t{index}"), "Read", json!({"n": index}))])
            .collect();
        assert_eq!(run_batches(&config, &mut state, &batches), [1, 1, 0, 0]);
        assert_eq!(state.warnings_injected, 2);
        assert_eq!(state.repeated_streak, 1);
    }

    #[test]
    fn a_zero_cap_never_writes_a_reminder() {
        let config = ModelAnomalyGuardConfig {
            max_budget_warnings_per_turn: Some(0),
            tool_call_warning_threshold: Some(1),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        assert_eq!(
            run_batches(&config, &mut state, &same_call_batches(4)),
            [0; 4]
        );
    }

    #[test]
    fn a_zero_threshold_turns_a_check_off() {
        let config = ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(0),
            tool_call_warning_threshold: Some(0),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        assert_eq!(
            run_batches(&config, &mut state, &same_call_batches(4)),
            [0; 4]
        );
        assert_eq!(state.repeated_streak, 0);
    }

    #[test]
    fn the_budget_is_off_by_default() {
        let config = ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(0),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        assert_eq!(state.check(&config, 10_000, &[]).len(), 0);
    }

    #[test]
    fn the_budget_fires_only_on_the_batch_that_crosses_it() {
        let config = ModelAnomalyGuardConfig {
            tool_call_warning_threshold: Some(4),
            repeated_tool_call_warning_threshold: Some(0),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        let batch = |count: usize| -> Vec<PendingCall> {
            (0..count).map(|_| call("t", "Read", json!({}))).collect()
        };
        assert!(state.check(&config, 3, &batch(3)).is_empty());
        // 从 3 跳到 6，越过了 4
        let reminders = state.check(&config, 6, &batch(3));
        assert!(reminders[0].starts_with("This turn has already made 6 tool calls."));
        assert!(state.check(&config, 7, &batch(1)).is_empty());
    }

    #[test]
    fn the_budget_comes_before_a_repeated_warning_and_shares_the_cap() {
        let config = ModelAnomalyGuardConfig {
            tool_call_warning_threshold: Some(1),
            repeated_tool_call_warning_threshold: Some(1),
            max_budget_warnings_per_turn: Some(2),
        };
        let mut state = AnomalyState::default();
        let reminders = state.check(&config, 1, &[call("a", "Read", json!({}))]);
        assert_eq!(reminders.len(), 2);
        assert!(reminders[0].starts_with("This turn"));
        assert!(reminders[1].starts_with("You have called"));

        let config = ModelAnomalyGuardConfig {
            max_budget_warnings_per_turn: Some(1),
            ..config
        };
        let mut state = AnomalyState::default();
        let reminders = state.check(&config, 1, &[call("a", "Read", json!({}))]);
        assert_eq!(reminders.len(), 1);
        assert!(reminders[0].starts_with("This turn"));
    }

    #[test]
    fn resetting_the_streak_keeps_the_warning_count() {
        let config = ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(2),
            max_budget_warnings_per_turn: Some(1),
            ..Default::default()
        };
        let mut state = AnomalyState::default();
        let batches = same_call_batches(2);
        assert_eq!(run_batches(&config, &mut state, &batches), [0, 1]);
        state.reset_streak();
        assert_eq!(state.repeated_signature, None);
        assert_eq!(state.repeated_streak, 0);
        // 重新累积一串，但本轮名额已用完
        assert_eq!(run_batches(&config, &mut state, &batches), [0, 0]);
        assert_eq!(state.warnings_injected, 1);
    }
}
