//! 一批工具调用的调度与执行：分组并行、权限、入参校验、取消、结果预算。
//!
//! 对应原 `core/src/tool/{scheduler,executor/*}.ts`。不变量：批次里每个
//! tool_use 都恰好得到一个结果块，顺序与调用顺序一致，任何退出路径都成立。
//!
//! 单次调用的顺序：校验 → 权限（ask 时交给用户确认）→ 执行 → 结果回填。

use std::sync::Arc;

use nocode_protocol::FileDiff;
use nocode_providers::{ContentBlock, ImageData};
use nocode_tools::{apply_result_budget, ProgressSink, Tool, ToolContext, ToolOutcome};
use serde_json::Value;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::event::AgentEvent;
use crate::file_diff;
use crate::model_step::PendingCall;
use crate::permission::{
    memory_file, permission_denied_content, visualize_file, PermissionAnswer, PermissionDecision,
    PermissionGate, PermissionRequest, PermissionUpdate, PermissionVerdict, RuleBehavior,
    RULE_USER_INTERACTION,
};
use crate::tool_input;
use crate::tool_search::{DEFERRED_TOOL_CALL_NAME, TOOL_SEARCH_NAME};

/// 工具自己的取消文字（原版 `ToolCancelled` 的默认 message）。
const TOOL_CANCELLED_CONTENT: &str = "Tool execution cancelled";
const TOOL_CANCELLED_AFTER_TURN_STOP: &str =
    "Tool cancelled because a previous tool result requested a turn stop.";
pub const USER_STOPPED_TOOL_RESULT_CONTENT: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";

/// 跑一批调用时的默认并发上限（`AgentConfig` 未覆盖时）。

/// 调度结果：同批内不可并行的调用各成一组，顺序执行；连续的并发安全调用并成一组。
/// 声明了破坏性的一律串行，哪怕同时声明了幂等（原版 `scheduler.ts` 的 `canRunInParallel`）。
fn group_calls(tools: &[Arc<dyn Tool>], calls: Vec<PendingCall>) -> Vec<Vec<PendingCall>> {
    let mut groups: Vec<(bool, Vec<PendingCall>)> = Vec::new();
    for call in calls {
        let safe = find_tool(tools, &call.name)
            .is_some_and(|t| !t.hints().destructive && t.concurrency_safe(&call.input));
        match groups.last_mut() {
            Some((true, group)) if safe => group.push(call),
            _ => groups.push((safe, vec![call])),
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

/// 规范名优先于别名。
fn find_tool<'a>(tools: &'a [Arc<dyn Tool>], name: &str) -> Option<&'a Arc<dyn Tool>> {
    tools
        .iter()
        .find(|t| t.name() == name)
        .or_else(|| tools.iter().find(|t| t.aliases().contains(&name)))
}

/// 入参先按工具语义规整，再按 schema 规整（[`tool_input::prepare_for`]）。
fn prepare_input(tool: &dyn Tool, input: Value) -> Value {
    tool_input::prepare_for(tool, tool.normalize_input(input))
}

/// 别名换成规范名，入参规整。权限、校验和并发判定看到的都是规整后的调用。
fn canonicalize_call(tools: &[Arc<dyn Tool>], mut call: PendingCall) -> PendingCall {
    if let Some(tool) = find_tool(tools, &call.name) {
        call.name = tool.name().to_string();
        call.input = prepare_input(tool.as_ref(), std::mem::take(&mut call.input));
    }
    call
}

/// `DeferredToolCall` 在调度前解包成目标工具（原版 `resolveDeferredToolCall`）：
/// 保留包装层身份用于错误回包，权限/校验都对真实目标生效，目标的入参照常规整。
/// 返回 `Some(failure)` 时调用保持原样并直接失败。
fn resolve_deferred_call(tools: &[Arc<dyn Tool>], call: &mut PendingCall) -> Option<ToolOutcome> {
    if call.name != DEFERRED_TOOL_CALL_NAME {
        return None;
    }
    let Some(wrapper) = find_tool(tools, DEFERRED_TOOL_CALL_NAME) else {
        return Some(ToolOutcome::failure(
            "DeferredToolCall is not available for this request.",
        ));
    };
    // 包装层先按它自己的 schema 校验，多余的参数照常报给模型
    if let Some(error) = tool_input::tool_schema_error(wrapper.as_ref(), &call.input) {
        return Some(ToolOutcome::err(error));
    }
    let invalid = || Some(ToolOutcome::failure("Invalid DeferredToolCall input."));
    let Some(object) = call.input.as_object() else {
        return invalid();
    };
    if object.len() != 2 || !object.contains_key("name") || !object.contains_key("input") {
        return invalid();
    }
    let Some(name) = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return invalid();
    };
    let Some(input) = object
        .get("input")
        .filter(|input| input.is_object())
        .cloned()
    else {
        return invalid();
    };
    let Some(target) = find_tool(tools, name) else {
        return Some(ToolOutcome::failure(format!(
            "Tool not available in this request: {name}"
        )));
    };
    let direct = target.name() == TOOL_SEARCH_NAME
        || target.name() == DEFERRED_TOOL_CALL_NAME
        || target.deferred_spec().is_none_or(|spec| spec.always_load);
    if direct {
        return Some(ToolOutcome::failure(format!(
            "Call {} directly using its normal tool call; DeferredToolCall only accepts deferred tools.",
            target.name()
        )));
    }
    call.name = target.name().to_string();
    call.input = prepare_input(target.as_ref(), input);
    call.input_error = None;
    None
}

/// 权限之前的入参校验：工具自己的校验，没有就按 schema 校验（[`tool_input`]）。
fn validate_input(tool: &dyn Tool, input: &Value) -> Option<String> {
    tool.validate_input(input)
        .or_else(|| tool_input::tool_schema_error(tool, input))
}

/// 单次调用的共享上下文（每个调用一份，跨 spawn 持有）。
#[derive(Clone)]
struct CallCx {
    tools: Arc<Vec<Arc<dyn Tool>>>,
    gate: Arc<dyn PermissionGate>,
    ctx: ToolContext,
    tx: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
}

/// 单次调用的产出。
struct CallOutput {
    block: ContentBlock,
    stop_turn: bool,
    file_diff: Option<FileDiff>,
}

impl From<ContentBlock> for CallOutput {
    fn from(block: ContentBlock) -> Self {
        Self {
            block,
            stop_turn: false,
            file_diff: None,
        }
    }
}

/// 权限流程的结论。
enum Permit {
    /// 放行，带最终要执行的入参。
    Allowed(Value),
    /// 拒绝，正文回给模型。
    Denied(String),
    /// 等待期间被用户停止。
    Stopped,
}

/// 权限询问的结果。
enum PermissionResponse {
    User(PermissionAnswer),
    Stopped,
}

/// 静态拒绝的正文：规则原因，再加闸门的模式说明（如 plan 只读提示）。
fn verdict_denial(verdict: &PermissionVerdict, tool: &str, notice: Option<String>) -> String {
    let reason = verdict
        .reason
        .clone()
        .unwrap_or_else(|| format!("Permission denied for {tool}"));
    match notice {
        Some(notice) => format!("{reason}\n{notice}"),
        None => reason,
    }
}

fn result_block(id: String, outcome: ToolOutcome) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id,
        content: outcome.output,
        is_error: !outcome.ok,
        images: outcome
            .images
            .into_iter()
            .map(|i| ImageData {
                media_type: i.media_type,
                data: i.data,
            })
            .collect(),
    }
}

fn stopped_block(id: String) -> ContentBlock {
    result_block(id, ToolOutcome::err(USER_STOPPED_TOOL_RESULT_CONTENT))
}

/// startNow 抢占的批次：被取消的工具不告诉模型「停下等用户」，下一条输入马上就到，
/// 保持工具自己的取消文字。
pub(crate) fn preempted_tool_results(mut results: Vec<ContentBlock>) -> Vec<ContentBlock> {
    for block in &mut results {
        if let ContentBlock::ToolResult { content, .. } = block {
            if content == USER_STOPPED_TOOL_RESULT_CONTENT {
                *content = TOOL_CANCELLED_CONTENT.to_string();
            }
        }
    }
    results
}

impl CallCx {
    async fn finish(&self, call: PendingCall, outcome: ToolOutcome) -> ContentBlock {
        self.finish_with_diff(call, outcome, None).await
    }

    async fn finish_with_diff(
        &self,
        call: PendingCall,
        outcome: ToolOutcome,
        file_diff: Option<FileDiff>,
    ) -> ContentBlock {
        let _ = self
            .tx
            .send(AgentEvent::ToolFinished {
                call_id: call.id.clone(),
                ok: outcome.ok,
                output: outcome.output.clone(),
                file_diff,
                images: outcome.images.clone(),
            })
            .await;
        result_block(call.id, outcome)
    }

    /// 需要用户确认时等待闸门回答。提问和计划审批的卡片由工具执行时弹出，
    /// 这类交互不叠权限卡，直接放行。
    async fn race_permission(
        &self,
        request: &PermissionRequest<'_>,
        verdict: &PermissionVerdict,
    ) -> PermissionResponse {
        if verdict.rule_id == RULE_USER_INTERACTION {
            return PermissionResponse::User(PermissionDecision::Allow.into());
        }
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => PermissionResponse::Stopped,
            answer = self.gate.prompt(request, verdict) => PermissionResponse::User(answer),
        }
    }

    /// 用户的回答落定为授权；一次性确认不产生任何持久授权。`Err` 是回给模型的拒绝正文。
    fn apply_answer(
        &self,
        tool: &str,
        verdict: &PermissionVerdict,
        answer: PermissionAnswer,
    ) -> Result<(), String> {
        match answer.decision {
            PermissionDecision::Deny => Err(permission_denied_content(answer.feedback.as_deref())),
            PermissionDecision::Allow => Ok(()),
            _ if verdict.user_once => Ok(()),
            PermissionDecision::AllowAlways => {
                self.gate.grant_session(tool);
                Ok(())
            }
            PermissionDecision::AllowProject => {
                self.apply_project_updates(&verdict.suggested_updates)
            }
        }
    }

    fn apply_project_updates(&self, updates: &[PermissionUpdate]) -> Result<(), String> {
        self.gate.apply_updates(updates).map_err(|error| {
            tracing::warn!("permission update failed: {error}");
            "Failed to persist project permission update".to_string()
        })
    }

    /// 没有规则引擎的闸门（测试替身、`-y`）：只有 `check`。
    async fn check_bare_gate(&self, request: &PermissionRequest<'_>, input: Value) -> Permit {
        let decision = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Permit::Stopped,
            decision = self.gate.check(request.tool, request.kind, request.summary, request.input) => decision,
        };
        if decision == PermissionDecision::AllowAlways {
            self.gate.grant_session(request.tool);
        }
        if decision == PermissionDecision::Deny {
            // 拒绝时带上闸门给的说明（如 plan 模式只读），帮助模型理解原因
            return Permit::Denied(match self.gate.deny_notice(request.tool, request.kind) {
                Some(reason) => format!("permission denied: {reason}"),
                None => "permission denied by user".to_string(),
            });
        }
        Permit::Allowed(input)
    }

    /// `resolveToolPermission`：静态裁决 → ask 时交给用户。
    async fn resolve_permission(
        &self,
        tool: &Arc<dyn Tool>,
        call: &PendingCall,
        ctx: &ToolContext,
        input: Value,
    ) -> Permit {
        if self.cancel.is_cancelled() {
            return Permit::Stopped;
        }
        let name = call.name.as_str();
        let kind = tool.permission_in_context(&input, ctx);
        let summary = tool.summarize_input(&input);
        let working_directory = ctx.cwd();
        let request = PermissionRequest {
            tool: name,
            kind,
            summary: &summary,
            input: &input,
            hints: tool.hints(),
            cwd: Some(&working_directory),
        };
        let Some(verdict) = self.gate.evaluate(&request) else {
            let cloned = input.clone();
            return self.check_bare_gate(&request, cloned).await;
        };
        let verdict = memory_file::apply(
            verdict,
            name,
            &input,
            ctx.memory_root.as_deref(),
            &working_directory,
        );
        // 交互视图片段：只有顶层会话有自己的视图目录
        let visualization_dir = ctx
            .storage_dir
            .as_deref()
            .zip(ctx.session_id.as_deref())
            .filter(|_| !ctx.subagent_scope)
            .and_then(|(storage, id)| crate::gen_ui::session_output_dir(storage, id));
        let verdict = visualize_file::apply(verdict, name, &input, visualization_dir.as_deref());
        match verdict.behavior {
            RuleBehavior::Allow => return Permit::Allowed(input),
            RuleBehavior::Deny => {
                let notice = self.gate.deny_notice(name, kind);
                return Permit::Denied(verdict_denial(&verdict, name, notice));
            }
            RuleBehavior::Ask => {}
        }
        match self.race_permission(&request, &verdict).await {
            PermissionResponse::Stopped => Permit::Stopped,
            PermissionResponse::User(answer) => match self.apply_answer(name, &verdict, answer) {
                Ok(()) => Permit::Allowed(input),
                Err(message) => Permit::Denied(message),
            },
        }
    }

    /// 进度直接进事件流；通道满时丢掉这一条，下一条会带上更新的状态。
    /// 只拿弱引用：后台 Bash、后台子代理会一直留着上下文，强引用会让这一轮的事件通道
    /// 等到后台任务结束才关；调用结束后再来的进度没人看，直接丢掉。
    fn progress_sink(&self, call_id: &str) -> ProgressSink {
        let tx = self.tx.downgrade();
        let call_id = call_id.to_string();
        ProgressSink::new(move |progress| {
            if let Some(tx) = tx.upgrade() {
                let _ = tx.try_send(AgentEvent::ToolProgress {
                    call_id: call_id.clone(),
                    progress,
                });
            }
        })
    }

    /// `None` 表示等到一半被用户停止。
    async fn execute(
        &self,
        tool: &Arc<dyn Tool>,
        call: &PendingCall,
        file_diff: &mut Option<FileDiff>,
    ) -> Option<ToolOutcome> {
        let name = call.name.as_str();
        let ctx = self
            .ctx
            .for_call(&call.id)
            .with_progress(self.progress_sink(&call.id));
        let input = match self
            .resolve_permission(tool, call, &ctx, call.input.clone())
            .await
        {
            Permit::Allowed(input) => input,
            Permit::Denied(message) => return Some(ToolOutcome::err(message)),
            Permit::Stopped => return None,
        };
        let before = file_diff::before(name, &input, &ctx.cwd());
        let limit = tool.timeout();
        let outcome = match limit {
            Some(limit) => {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return None,
                    outcome = tool.execute(&input, &ctx) => outcome,
                    _ = tokio::time::sleep(limit) => {
                        // 只取消这一条调用：MCP 的 options.cancel 用的就是它
                        ctx.cancel.cancel();
                        ToolOutcome::err(format!(
                            "Tool execution timed out after {}ms",
                            limit.as_millis()
                        ))
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return None,
                    outcome = tool.execute(&input, &ctx) => outcome,
                }
            }
        };
        if outcome.ok {
            *file_diff = before.and_then(file_diff::Before::diff);
        }
        Some(outcome)
    }

    async fn run(self, mut call: PendingCall) -> CallOutput {
        if self.cancel.is_cancelled() {
            return stopped_block(call.id).into();
        }
        if let Some(failure) = resolve_deferred_call(&self.tools, &mut call) {
            let _ = self
                .tx
                .send(AgentEvent::ToolStarted {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    summary: String::new(),
                })
                .await;
            return self.finish(call, failure).await.into();
        }
        let Some(tool) = find_tool(&self.tools, &call.name).cloned() else {
            let _ = self
                .tx
                .send(AgentEvent::ToolStarted {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    summary: String::new(),
                })
                .await;
            let message = format!(
                "<tool_use_error>Error: No such tool available: {}</tool_use_error>",
                call.name
            );
            return self.finish(call, ToolOutcome::err(message)).await.into();
        };
        let summary = tool.summarize_input(&call.input);
        let _ = self
            .tx
            .send(AgentEvent::ToolStarted {
                call_id: call.id.clone(),
                name: call.name.clone(),
                summary,
            })
            .await;
        if let Some(note) = &call.input_error {
            tracing::warn!("tool `{}` got malformed input: {note}", call.name);
        }
        if let Some(message) = validate_input(tool.as_ref(), &call.input) {
            return self.finish(call, ToolOutcome::err(message)).await.into();
        }
        let mut stop_turn = false;
        let mut file_diff = None;
        let block = match self.execute(&tool, &call, &mut file_diff).await {
            Some(outcome) => {
                let outcome = apply_result_budget(
                    tool.name(),
                    outcome,
                    &tool.result_budget(),
                    &self.ctx,
                    &call.id,
                );
                stop_turn = outcome.stop_turn;
                self.finish_with_diff(call, outcome, file_diff.clone())
                    .await
            }
            None => {
                self.finish(call, ToolOutcome::err(USER_STOPPED_TOOL_RESULT_CONTENT))
                    .await
            }
        };
        CallOutput {
            block,
            stop_turn,
            file_diff,
        }
    }

    /// 前面的结果要求结束本轮：这个调用不执行，结果仍要回给模型。
    async fn cancel_after_stop(&self, call: PendingCall) -> ContentBlock {
        let _ = self
            .tx
            .send(AgentEvent::ToolStarted {
                call_id: call.id.clone(),
                name: call.name.clone(),
                summary: String::new(),
            })
            .await;
        self.finish(call, ToolOutcome::err(TOOL_CANCELLED_AFTER_TURN_STOP))
            .await
    }
}

pub(crate) struct BatchOutcome {
    pub results: Vec<ContentBlock>,
    pub interrupted: bool,
    /// 有结果要求结束本轮。
    pub stop_turn: bool,
    /// 改过文件的调用的行级 diff，按调用 id。
    pub file_diffs: Vec<(String, FileDiff)>,
}

/// 执行一批调用。工具在独立任务里跑：真正并行，且单个工具 panic 不会带崩整轮。
pub(crate) async fn run_batch(
    tools: &[Arc<dyn Tool>],
    gate: &Arc<dyn PermissionGate>,
    ctx: &ToolContext,
    tx: &mpsc::Sender<AgentEvent>,
    cancel: &CancellationToken,
    max_concurrency: usize,
    calls: Vec<PendingCall>,
) -> BatchOutcome {
    // 目录跟着本次实际工具集走：子 agent 的 ToolSearch 只搜得到自己范围内的延迟工具。
    let deferred_tools: Vec<nocode_tools::DeferredToolSpec> = tools
        .iter()
        .filter_map(|tool| tool.deferred_spec().cloned())
        .collect();
    let cx = CallCx {
        tools: Arc::new(tools.to_vec()),
        gate: gate.clone(),
        ctx: ctx.clone().with_deferred_tools(deferred_tools),
        tx: tx.clone(),
        cancel: cancel.clone(),
    };
    let permits = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let mut results = Vec::with_capacity(calls.len());
    let mut file_diffs = Vec::new();
    let calls = calls
        .into_iter()
        .map(|call| canonicalize_call(tools, call))
        .collect();
    let mut stop_turn = false;
    let mut groups = group_calls(tools, calls).into_iter();
    for group in groups.by_ref() {
        let handles: Vec<(String, tokio::task::JoinHandle<CallOutput>)> = group
            .into_iter()
            .map(|call| {
                let id = call.id.clone();
                let cx = cx.clone();
                let permits = permits.clone();
                let task = tokio::spawn(async move {
                    let _permit = permits.acquire_owned().await;
                    cx.run(call).await
                });
                (id, task)
            })
            .collect();
        // 后面的组不因前面的失败而跳过（结果都要回给模型），只被取消打断
        for (id, task) in handles {
            match task.await {
                Ok(output) => {
                    results.push(output.block);
                    stop_turn |= output.stop_turn;
                    if let Some(diff) = output.file_diff {
                        file_diffs.push((id, diff));
                    }
                }
                Err(e) => results.push(result_block(
                    id,
                    ToolOutcome::err(format!("tool task failed: {e}")),
                )),
            }
        }
        if stop_turn {
            break;
        }
    }
    for call in groups.flatten() {
        results.push(cx.cancel_after_stop(call).await);
    }
    BatchOutcome {
        interrupted: cancel.is_cancelled(),
        results,
        stop_turn,
        file_diffs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use nocode_tools::{DeferredToolSpec, PermissionKind};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::permission::AlwaysAllowGate;
    use crate::tool_search::DeferredToolCallTool;

    /// 记录同时在跑的最大数量。
    #[derive(Default)]
    struct Probe {
        running: AtomicUsize,
        peak: AtomicUsize,
    }

    struct SlowTool {
        name: &'static str,
        kind: PermissionKind,
        probe: Arc<Probe>,
    }

    #[async_trait]
    impl Tool for SlowTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "slow"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object", "properties": {"n": {"type": "integer"}}})
        }
        fn permission(&self) -> PermissionKind {
            self.kind
        }
        async fn execute(&self, input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            let now = self.probe.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.probe.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            self.probe.running.fetch_sub(1, Ordering::SeqCst);
            ToolOutcome::ok(format!("done {}", input["n"]))
        }
    }

    struct StrictTool;
    #[async_trait]
    impl Tool for StrictTool {
        fn name(&self) -> &str {
            "strict"
        }
        fn description(&self) -> &str {
            "strict"
        }
        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}},
                "required": ["path"]
            })
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::ReadOnly
        }
        async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok("")
        }
    }

    /// 延迟工具：直接调用会失败，经 DeferredToolCall 解包后才执行。
    struct DeferredEchoTool;

    fn echo_spec() -> &'static DeferredToolSpec {
        static SPEC: std::sync::OnceLock<DeferredToolSpec> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| DeferredToolSpec {
            name: "echo".to_string(),
            description: "Echo input".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
            server: Some("demo".to_string()),
            tool: Some("echo".to_string()),
            search_hint: None,
            always_load: false,
        })
    }

    #[async_trait]
    impl Tool for DeferredEchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echo input"
        }
        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            })
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::ReadOnly
        }
        fn deferred_spec(&self) -> Option<&DeferredToolSpec> {
            Some(echo_spec())
        }
        async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok(format!(
                "echo {} catalog={}",
                input["text"].as_str().unwrap_or_default(),
                ctx.deferred_tools().len()
            ))
        }
    }

    struct HangTool;
    #[async_trait]
    impl Tool for HangTool {
        fn name(&self) -> &str {
            "hang"
        }
        fn description(&self) -> &str {
            "hang"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::Execute
        }
        async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            std::future::pending::<()>().await;
            ToolOutcome::ok("never")
        }
    }

    struct TimedHangTool;
    #[async_trait]
    impl Tool for TimedHangTool {
        fn name(&self) -> &str {
            "timed"
        }
        fn description(&self) -> &str {
            "timed"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::Execute
        }
        fn timeout(&self) -> Option<Duration> {
            Some(Duration::from_millis(20))
        }
        async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            std::future::pending::<()>().await;
            ToolOutcome::ok("never")
        }
    }

    struct PanicTool;
    #[async_trait]
    impl Tool for PanicTool {
        fn name(&self) -> &str {
            "boom"
        }
        fn description(&self) -> &str {
            "boom"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::Execute
        }
        async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            panic!("tool bug");
        }
    }

    fn call(id: &str, name: &str, input: Value) -> PendingCall {
        PendingCall {
            id: id.into(),
            name: name.into(),
            input,
            input_error: None,
        }
    }

    async fn run_calls(
        tools: Vec<Arc<dyn Tool>>,
        calls: Vec<PendingCall>,
        cancel: CancellationToken,
    ) -> BatchOutcome {
        run_calls_with_limit(
            tools,
            calls,
            cancel,
            crate::agent::DEFAULT_MAX_TOOL_CONCURRENCY,
        )
        .await
    }

    async fn run_calls_with_limit(
        tools: Vec<Arc<dyn Tool>>,
        calls: Vec<PendingCall>,
        cancel: CancellationToken,
        max_concurrency: usize,
    ) -> BatchOutcome {
        let gate: Arc<dyn PermissionGate> = Arc::new(AlwaysAllowGate);
        let (tx, mut rx) = mpsc::channel(256);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let ctx = ToolContext::new(std::env::temp_dir());
        run_batch(&tools, &gate, &ctx, &tx, &cancel, max_concurrency, calls).await
    }

    fn content(block: &ContentBlock) -> (&str, &str, bool) {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => (tool_use_id, content, *is_error),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_only_calls_run_in_parallel_and_keep_order() {
        let probe = Arc::new(Probe::default());
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(SlowTool {
            name: "read",
            kind: PermissionKind::ReadOnly,
            probe: probe.clone(),
        })];
        let calls = (0..4)
            .map(|i| call(&format!("c{i}"), "read", json!({"n": i})))
            .collect();
        let outcome = run_calls(tools, calls, CancellationToken::new()).await;
        assert!(probe.peak.load(Ordering::SeqCst) >= 2);
        let ids: Vec<&str> = outcome.results.iter().map(|b| content(b).0).collect();
        assert_eq!(ids, ["c0", "c1", "c2", "c3"]);
        assert_eq!(content(&outcome.results[3]).1, "done 3");
    }

    #[tokio::test]
    async fn a_timed_out_tool_returns_a_timeout_error() {
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(TimedHangTool)];
        let outcome = run_calls(
            tools,
            vec![call("t1", "timed", json!({}))],
            CancellationToken::new(),
        )
        .await;
        let (id, text, is_error) = content(&outcome.results[0]);
        assert_eq!(id, "t1");
        assert!(is_error, "{text}");
        assert!(text.contains("timed out after 20ms"), "{text}");
    }

    #[tokio::test]
    async fn configured_concurrency_limits_parallel_calls() {
        let probe = Arc::new(Probe::default());
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(SlowTool {
            name: "read",
            kind: PermissionKind::ReadOnly,
            probe: probe.clone(),
        })];
        let calls = (0..4)
            .map(|i| call(&format!("c{i}"), "read", json!({"n": i})))
            .collect();
        let outcome = run_calls_with_limit(tools, calls, CancellationToken::new(), 1).await;
        assert_eq!(probe.peak.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.results.len(), 4);
    }

    #[tokio::test]
    async fn write_calls_run_one_at_a_time() {
        let probe = Arc::new(Probe::default());
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(SlowTool {
            name: "write",
            kind: PermissionKind::Write,
            probe: probe.clone(),
        })];
        let calls = (0..3)
            .map(|i| call(&format!("c{i}"), "write", json!({"n": i})))
            .collect();
        run_calls(tools, calls, CancellationToken::new()).await;
        assert_eq!(probe.peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_write_splits_parallel_groups() {
        let probe = Arc::new(Probe::default());
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(SlowTool {
                name: "read",
                kind: PermissionKind::ReadOnly,
                probe: probe.clone(),
            }),
            Arc::new(SlowTool {
                name: "write",
                kind: PermissionKind::Write,
                probe: probe.clone(),
            }),
        ];
        let groups = group_calls(
            &tools,
            vec![
                call("a", "read", json!({})),
                call("b", "read", json!({})),
                call("c", "write", json!({})),
                call("d", "read", json!({})),
            ],
        );
        let sizes: Vec<usize> = groups.iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 1, 1]);
    }

    /// 像 MCP 工具那样自报提示：破坏性 + 幂等。
    struct HintedTool {
        name: &'static str,
        destructive: bool,
    }

    #[async_trait]
    impl Tool for HintedTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "hinted"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::Execute
        }
        fn hints(&self) -> nocode_tools::ToolHints {
            nocode_tools::ToolHints {
                read_only: false,
                destructive: self.destructive,
            }
        }
        fn concurrency_safe(&self, _input: &Value) -> bool {
            true
        }
        async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok("done")
        }
    }

    #[test]
    fn destructive_tools_run_alone_even_when_idempotent() {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(HintedTool {
                name: "drop",
                destructive: true,
            }),
            Arc::new(HintedTool {
                name: "upsert",
                destructive: false,
            }),
        ];
        let groups = group_calls(
            &tools,
            vec![
                call("a", "drop", json!({})),
                call("b", "drop", json!({})),
                call("c", "upsert", json!({})),
                call("d", "upsert", json!({})),
            ],
        );
        let sizes: Vec<usize> = groups.iter().map(Vec::len).collect();
        assert_eq!(sizes, [1, 1, 2]);
    }

    #[tokio::test]
    async fn missing_required_and_wrong_type_go_back_to_the_model() {
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(StrictTool)];
        let outcome = run_calls(
            tools,
            vec![call("c", "strict", json!({"limit": "ten"}))],
            CancellationToken::new(),
        )
        .await;
        let (_, text, is_error) = content(&outcome.results[0]);
        assert!(is_error);
        assert!(
            text.starts_with(
                "<tool_use_error>InputValidationError: strict failed due to the following issues:"
            ),
            "{text}"
        );
        assert!(
            text.contains("The required parameter `path` is missing"),
            "{text}"
        );
        assert!(
            // 原版 integer 遇到非数字时报 `number`
            text.contains(
                "The parameter `limit` type is expected as `number` but provided as `string`"
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn unknown_tool_is_reported_to_the_model() {
        let outcome = run_calls(
            vec![],
            vec![call("c", "nope", json!({}))],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            content(&outcome.results[0]).1,
            "<tool_use_error>Error: No such tool available: nope</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn deferred_tool_call_rewrites_to_the_target_and_fills_the_catalog() {
        let tools: Vec<Arc<dyn Tool>> =
            vec![Arc::new(DeferredEchoTool), Arc::new(DeferredToolCallTool)];
        let outcome = run_calls(
            tools,
            vec![call(
                "c",
                DEFERRED_TOOL_CALL_NAME,
                json!({"name": "echo", "input": {"text": "hi"}}),
            )],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(content(&outcome.results[0]).1, "echo hi catalog=1");
    }

    #[tokio::test]
    async fn deferred_tool_call_rejects_resident_and_unknown_targets() {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(StrictTool),
            Arc::new(DeferredEchoTool),
            Arc::new(DeferredToolCallTool),
        ];
        let resident = run_calls(
            tools.clone(),
            vec![call(
                "a",
                DEFERRED_TOOL_CALL_NAME,
                json!({"name": "strict", "input": {"path": "x"}}),
            )],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            content(&resident.results[0]).1,
            "<tool_use_error>Call strict directly using its normal tool call; DeferredToolCall only accepts deferred tools.</tool_use_error>"
        );

        let unknown = run_calls(
            tools.clone(),
            vec![call(
                "b",
                DEFERRED_TOOL_CALL_NAME,
                json!({"name": "nope", "input": {}}),
            )],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            content(&unknown.results[0]).1,
            "<tool_use_error>Tool not available in this request: nope</tool_use_error>"
        );

        // 包装层的多余参数照常报给模型
        let extra = run_calls(
            tools.clone(),
            vec![call(
                "c",
                DEFERRED_TOOL_CALL_NAME,
                json!({"name": "echo", "input": {}, "extra": true}),
            )],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            content(&extra.results[0]).1,
            "<tool_use_error>InputValidationError: DeferredToolCall failed due to the following issue:\nAn unexpected parameter `extra` was provided</tool_use_error>"
        );

        let invalid = run_calls(
            tools,
            vec![call(
                "d",
                DEFERRED_TOOL_CALL_NAME,
                json!({"name": "  ", "input": {}}),
            )],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            content(&invalid.results[0]).1,
            "<tool_use_error>Invalid DeferredToolCall input.</tool_use_error>"
        );
    }

    /// 原样回显入参的延迟工具。
    struct DeferredJsonTool;

    fn json_spec() -> &'static DeferredToolSpec {
        static SPEC: std::sync::OnceLock<DeferredToolSpec> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| DeferredToolSpec {
            name: "json_echo".to_string(),
            description: "Echo raw input".to_string(),
            input_schema: DeferredJsonTool.input_schema(),
            server: None,
            tool: None,
            search_hint: None,
            always_load: false,
        })
    }

    #[async_trait]
    impl Tool for DeferredJsonTool {
        fn name(&self) -> &str {
            "json_echo"
        }
        fn description(&self) -> &str {
            "Echo raw input"
        }
        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer"},
                    "mode": {"type": "string", "default": "fast"}
                }
            })
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::ReadOnly
        }
        fn deferred_spec(&self) -> Option<&DeferredToolSpec> {
            Some(json_spec())
        }
        async fn execute(&self, input: &Value, _ctx: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok(input.to_string())
        }
    }

    #[tokio::test]
    async fn deferred_targets_are_prepared_like_direct_calls() {
        let tools: Vec<Arc<dyn Tool>> =
            vec![Arc::new(DeferredJsonTool), Arc::new(DeferredToolCallTool)];
        let outcome = run_calls(
            tools,
            vec![call(
                "c",
                DEFERRED_TOOL_CALL_NAME,
                json!({"name": "json_echo", "input": {"count": 2.0, "noise": true}}),
            )],
            CancellationToken::new(),
        )
        .await;
        // 整数还原、补默认值、去掉多余的键
        assert_eq!(
            content(&outcome.results[0]).1,
            r#"{"count":2,"mode":"fast"}"#
        );
    }

    #[test]
    fn tool_search_fills_the_default_max_results() {
        let tool = crate::tool_search::ToolSearchTool;
        let input = prepare_input(&tool, json!({"query": "x"}));
        assert_eq!(input, json!({"query": "x", "max_results": 5}));
        assert_eq!(validate_input(&tool, &input), None);
        assert_eq!(
            prepare_input(&tool, json!({"query": "x", "max_results": 2})),
            json!({"query": "x", "max_results": 2})
        );
    }

    #[tokio::test]
    async fn empty_output_gets_a_placeholder() {
        let outcome = run_calls(
            vec![Arc::new(StrictTool)],
            vec![call("c", "strict", json!({"path": "x"}))],
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            content(&outcome.results[0]).1,
            "(strict completed with no output)"
        );
    }

    #[tokio::test]
    async fn cancel_stops_running_tool_and_skips_the_rest() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger.cancel();
        });
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(HangTool)];
        let outcome = run_calls(
            tools,
            vec![call("a", "hang", json!({})), call("b", "hang", json!({}))],
            cancel,
        )
        .await;
        assert!(outcome.interrupted);
        assert_eq!(outcome.results.len(), 2);
        for block in &outcome.results {
            let (_, text, is_error) = content(block);
            assert!(is_error);
            assert_eq!(text, USER_STOPPED_TOOL_RESULT_CONTENT);
        }
    }

    #[tokio::test]
    async fn panicking_tool_still_produces_a_result() {
        let outcome = run_calls(
            vec![Arc::new(PanicTool)],
            vec![call("c", "boom", json!({}))],
            CancellationToken::new(),
        )
        .await;
        let (id, text, is_error) = content(&outcome.results[0]);
        assert_eq!(id, "c");
        assert!(is_error);
        assert!(text.contains("tool task failed"), "{text}");
    }

    struct BigTool;
    #[async_trait]
    impl Tool for BigTool {
        fn name(&self) -> &str {
            "big"
        }
        fn aliases(&self) -> &[&str] {
            &["huge"]
        }
        fn description(&self) -> &str {
            "big"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object", "properties": {"flag": {"type": "boolean"}}})
        }
        fn permission(&self) -> PermissionKind {
            PermissionKind::ReadOnly
        }
        fn normalize_input(&self, mut input: Value) -> Value {
            nocode_tools::traits::normalize_semantic_bool(&mut input, "flag");
            input
        }
        async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
            if input.get("flag").is_some() {
                return ToolOutcome::ok(format!(
                    "call {}",
                    ctx.tool_call_id.as_deref().unwrap_or("none")
                ));
            }
            ToolOutcome::ok("中".repeat(50_000))
        }
    }

    #[tokio::test]
    async fn oversized_output_is_cut_on_a_char_boundary() {
        let outcome = run_calls(
            vec![Arc::new(BigTool)],
            vec![call("c", "big", json!({}))],
            CancellationToken::new(),
        )
        .await;
        let (_, cut, is_error) = content(&outcome.results[0]);
        assert!(!is_error);
        assert!(cut.len() <= 100_000);
        assert!(
            cut.contains("[Tool output truncated by resultBudget: originalBytes=150000"),
            "{}",
            &cut[cut.len() - 120..]
        );
    }

    #[tokio::test]
    async fn aliases_resolve_and_inputs_are_normalized_before_validation() {
        let outcome = run_calls(
            vec![Arc::new(BigTool)],
            vec![call("c9", "huge", json!({"flag": "yes"}))],
            CancellationToken::new(),
        )
        .await;
        let (_, text, is_error) = content(&outcome.results[0]);
        assert!(!is_error, "{text}");
        assert_eq!(text, "call c9");
    }

    /// 后台 Bash、后台子代理会把调用的上下文留到调用结束之后：进度出口不能因此拖住这一轮的事件通道。
    #[tokio::test]
    async fn contexts_kept_past_the_call_do_not_hold_the_event_channel_open() {
        struct Lingering(Arc<std::sync::Mutex<Option<ToolContext>>>);
        #[async_trait]
        impl Tool for Lingering {
            fn name(&self) -> &str {
                "linger"
            }
            fn description(&self) -> &str {
                "linger"
            }
            fn input_schema(&self) -> Value {
                json!({"type": "object"})
            }
            fn permission(&self) -> PermissionKind {
                PermissionKind::ReadOnly
            }
            async fn execute(&self, _input: &Value, ctx: &ToolContext) -> ToolOutcome {
                ctx.report_progress(nocode_tools::ToolProgress {
                    message: Some("started".to_string()),
                    ..Default::default()
                });
                *self.0.lock().unwrap() = Some(ctx.clone());
                ToolOutcome::ok("launched")
            }
        }
        let kept = Arc::new(std::sync::Mutex::new(None));
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Lingering(kept.clone()))];
        let gate: Arc<dyn PermissionGate> = Arc::new(AlwaysAllowGate);
        let (tx, mut rx) = mpsc::channel(256);
        let ctx = ToolContext::new(std::env::temp_dir());
        let calls = vec![call("c1", "linger", json!({}))];
        run_batch(&tools, &gate, &ctx, &tx, &CancellationToken::new(), 4, calls).await;
        drop(tx);
        let mut progress = 0;
        let drained = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = rx.recv().await {
                if matches!(event, AgentEvent::ToolProgress { .. }) {
                    progress += 1;
                }
            }
        })
        .await;
        assert!(drained.is_ok(), "批次结束后事件通道应当关闭");
        assert_eq!(progress, 1);
        // 调用结束后再报的进度没有去处，直接丢掉
        let late = kept.lock().unwrap().take().expect("上下文还在");
        late.report_progress(nocode_tools::ToolProgress::default());
    }

    #[test]
    fn canonical_names_win_over_aliases() {
        struct Shadow;
        #[async_trait]
        impl Tool for Shadow {
            fn name(&self) -> &str {
                "huge"
            }
            fn description(&self) -> &str {
                "shadow"
            }
            fn input_schema(&self) -> Value {
                json!({"type": "object"})
            }
            fn permission(&self) -> PermissionKind {
                PermissionKind::ReadOnly
            }
            async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
                ToolOutcome::ok("")
            }
        }
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(BigTool), Arc::new(Shadow)];
        assert_eq!(find_tool(&tools, "huge").unwrap().description(), "shadow");
    }
}
