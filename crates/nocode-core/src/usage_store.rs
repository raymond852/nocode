//! 本机用量记录：模型请求、turn、工具调用三张表，只留在本地，不上报。
//!
//! 对应原 `adapters/src/storage/session-store/repositories/usage.ts`。原版存 SQLite，
//! 这边按天写 JSONL：一行一条终态记录，保留 30 天，过期的文件整个删掉。设置页的用量
//! 统计还没做，目前只写不读。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nocode_providers::Usage;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::event::AgentEvent;

pub const USAGE_RETENTION_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;
const USAGE_RETENTION_MS: i64 = USAGE_RETENTION_DAYS * DAY_MS;
const FILE_PREFIX: &str = "usage-";
const FILE_SUFFIX: &str = ".jsonl";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 归一后的 token 数。`input` 是总输入（含缓存），与原表口径一致。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_creation: u64,
    pub cache_read: u64,
    pub total: u64,
}

impl From<&Usage> for TokenCounts {
    fn from(usage: &Usage) -> Self {
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_creation = usage.cache_creation_input_tokens.unwrap_or(0);
        let input = usage.input_tokens + cache_read + cache_creation;
        Self {
            input,
            output: usage.output_tokens,
            reasoning: usage.reasoning_tokens.unwrap_or(0),
            cache_creation,
            cache_read,
            total: input + usage.output_tokens,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageRecord {
    pub id: String,
    pub session_id: String,
    pub query_source: String,
    pub model_id: String,
    /// `completed` / `error` / `cancelled`。
    pub status: String,
    pub started_at: i64,
    pub duration_ms: u64,
    pub time_to_first_token_ms: Option<u64>,
    pub finish_reason: Option<String>,
    pub tool_call_count: u64,
    pub tokens: TokenCounts,
    pub context_exceeded: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnUsageRecord {
    pub session_id: String,
    pub turn_id: String,
    pub status: String,
    pub started_at: i64,
    pub duration_ms: u64,
    pub model_request_count: u64,
    pub tool_call_count: u64,
    pub tool_error_count: u64,
    pub tokens: TokenCounts,
    pub retryable: bool,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolUsageRecord {
    pub id: String,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub status: String,
    pub started_at: i64,
    pub duration_ms: u64,
    pub output_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "table", rename_all = "snake_case")]
enum UsageRow {
    Model(ModelUsageRecord),
    Turn(TurnUsageRecord),
    Tool(ToolUsageRecord),
}

impl UsageRow {
    fn started_at(&self) -> i64 {
        match self {
            Self::Model(record) => record.started_at,
            Self::Turn(record) => record.started_at,
            Self::Tool(record) => record.started_at,
        }
    }
}

/// 用量目录。写失败只记日志：统计不能影响对话。
#[derive(Debug)]
pub struct UsageStore {
    dir: PathBuf,
    pruned_day: AtomicI64,
}

impl UsageStore {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            pruned_day: AtomicI64::new(i64::MIN),
        }
    }

    pub fn default_location() -> Self {
        Self::new(
            nocode_providers::config::data_dir()
                .join("v2")
                .join("usage"),
        )
    }

    fn path_for_day(&self, day: i64) -> PathBuf {
        self.dir.join(format!("{FILE_PREFIX}{day}{FILE_SUFFIX}"))
    }

    fn try_append(&self, row: &UsageRow) -> std::io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut line = serde_json::to_string(row).map_err(std::io::Error::other)?;
        line.push('\n');
        let day = row.started_at().div_euclid(DAY_MS);
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path_for_day(day))?
            .write_all(line.as_bytes())
    }

    fn append(&self, row: UsageRow) {
        if let Err(e) = self.try_append(&row) {
            tracing::warn!("usage record dropped: {e}");
        }
        let now = now_ms();
        let today = now.div_euclid(DAY_MS);
        if self.pruned_day.swap(today, Ordering::Relaxed) != today {
            self.prune(now - USAGE_RETENTION_MS);
        }
    }

    pub fn record_model(&self, record: ModelUsageRecord) {
        self.append(UsageRow::Model(record));
    }

    pub fn record_turn(&self, record: TurnUsageRecord) {
        self.append(UsageRow::Turn(record));
    }

    pub fn record_tool(&self, record: ToolUsageRecord) {
        self.append(UsageRow::Tool(record));
    }

    fn day_files(&self) -> Vec<(i64, PathBuf)> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut files: Vec<(i64, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let day = name
                    .to_str()?
                    .strip_prefix(FILE_PREFIX)?
                    .strip_suffix(FILE_SUFFIX)?
                    .parse()
                    .ok()?;
                Some((day, entry.path()))
            })
            .collect();
        files.sort();
        files
    }

    /// 测试用：读回写下的全部记录，按表分开。
    #[cfg(test)]
    pub(crate) fn recorded(
        &self,
    ) -> (
        Vec<ModelUsageRecord>,
        Vec<TurnUsageRecord>,
        Vec<ToolUsageRecord>,
    ) {
        use std::io::{BufRead, BufReader};
        let (mut models, mut turns, mut tools) = (Vec::new(), Vec::new(), Vec::new());
        for (_, path) in self.day_files() {
            for line in BufReader::new(fs::File::open(path).unwrap()).lines() {
                match serde_json::from_str(&line.unwrap()).unwrap() {
                    UsageRow::Model(record) => models.push(record),
                    UsageRow::Turn(record) => turns.push(record),
                    UsageRow::Tool(record) => tools.push(record),
                }
            }
        }
        (models, turns, tools)
    }

    /// 删掉整天都早于 `before_time` 的文件；边界那天的旧行在读取时过滤。
    pub fn prune(&self, before_time: i64) {
        for (day, path) in self.day_files() {
            if (day + 1) * DAY_MS <= before_time {
                if let Err(e) = fs::remove_file(&path) {
                    tracing::warn!("cannot prune {}: {e}", path.display());
                }
            }
        }
    }
}

/// 一次模型请求的计时器。
pub(crate) struct UsageMeter {
    store: Arc<UsageStore>,
    session_id: String,
    query_source: String,
    started_at: i64,
    started: Instant,
    first_token: Option<Duration>,
}

/// 一次模型请求的结局。
pub(crate) struct ModelCallSummary {
    pub status: &'static str,
    pub model: String,
    pub finish_reason: Option<String>,
    pub tool_call_count: u64,
    pub usage: Option<Usage>,
    pub context_exceeded: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

impl UsageMeter {
    pub fn start(store: Arc<UsageStore>, session_id: &str, query_source: &str) -> Self {
        Self {
            store,
            session_id: session_id.to_string(),
            query_source: query_source.to_string(),
            started_at: now_ms(),
            started: Instant::now(),
            first_token: None,
        }
    }

    pub fn observe_output(&mut self) {
        self.first_token
            .get_or_insert_with(|| self.started.elapsed());
    }

    pub fn finish(self, summary: ModelCallSummary) {
        self.store.record_model(ModelUsageRecord {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session_id,
            query_source: self.query_source,
            model_id: summary.model,
            status: summary.status.to_string(),
            started_at: self.started_at,
            duration_ms: self.started.elapsed().as_millis() as u64,
            time_to_first_token_ms: self.first_token.map(|elapsed| elapsed.as_millis() as u64),
            finish_reason: summary.finish_reason,
            tool_call_count: summary.tool_call_count,
            tokens: summary
                .usage
                .as_ref()
                .map(TokenCounts::from)
                .unwrap_or_default(),
            context_exceeded: summary.context_exceeded,
            error_code: summary.error_code,
            error_message: summary.error_message,
        });
    }
}

struct RunningTool {
    name: String,
    started_at: i64,
    started: Instant,
}

/// 在工具事件的通路上计时：转发全部事件，工具结束时写一条记录。
pub(crate) fn meter_tool_events(
    store: Arc<UsageStore>,
    session_id: &str,
    downstream: mpsc::Sender<AgentEvent>,
) -> (mpsc::Sender<AgentEvent>, tokio::task::JoinHandle<()>) {
    let session_id = session_id.to_string();
    let (tx, mut rx) = mpsc::channel(64);
    let task = tokio::spawn(async move {
        let mut running: HashMap<String, RunningTool> = HashMap::new();
        while let Some(event) = rx.recv().await {
            match &event {
                AgentEvent::ToolStarted { call_id, name, .. } => {
                    running.insert(
                        call_id.clone(),
                        RunningTool {
                            name: name.clone(),
                            started_at: now_ms(),
                            started: Instant::now(),
                        },
                    );
                }
                AgentEvent::ToolFinished {
                    call_id,
                    ok,
                    output,
                    ..
                } => {
                    if let Some(tool) = running.remove(call_id) {
                        store.record_tool(ToolUsageRecord {
                            id: uuid::Uuid::new_v4().to_string(),
                            session_id: session_id.clone(),
                            tool_call_id: call_id.clone(),
                            tool_name: tool.name,
                            status: if *ok { "completed" } else { "error" }.to_string(),
                            started_at: tool.started_at,
                            duration_ms: tool.started.elapsed().as_millis() as u64,
                            output_bytes: output.len() as u64,
                        });
                    }
                }
                _ => {}
            }
            // 下游关掉后继续收：工具批次不能卡在发送上
            let _ = downstream.send(event).await;
        }
    });
    (tx, task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn stored_days(store: &UsageStore) -> BTreeSet<i64> {
        store.day_files().into_iter().map(|(day, _)| day).collect()
    }

    fn store() -> (tempfile::TempDir, UsageStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path().join("usage"));
        (dir, store)
    }

    /// 查询窗口内的整点：保留期按当前时间算，夹具不能用写死的时间戳。
    fn day_start(days_ago: i64) -> i64 {
        (now_ms().div_euclid(DAY_MS) - days_ago) * DAY_MS
    }

    fn tokens(input: u64, output: u64) -> TokenCounts {
        TokenCounts {
            input,
            output,
            total: input + output,
            ..Default::default()
        }
    }

    fn model(
        session: &str,
        source: &str,
        model_id: &str,
        at: i64,
        counts: TokenCounts,
    ) -> ModelUsageRecord {
        ModelUsageRecord {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.into(),
            query_source: source.into(),
            model_id: model_id.into(),
            status: "completed".into(),
            started_at: at,
            duration_ms: 10,
            time_to_first_token_ms: None,
            finish_reason: Some("end_turn".into()),
            tool_call_count: 0,
            tokens: counts,
            context_exceeded: false,
            error_code: None,
            error_message: None,
        }
    }

    fn turn(session: &str, status: &str, at: i64, duration_ms: u64) -> TurnUsageRecord {
        TurnUsageRecord {
            session_id: session.into(),
            turn_id: uuid::Uuid::new_v4().to_string(),
            status: status.into(),
            started_at: at,
            duration_ms,
            model_request_count: 1,
            tool_call_count: 0,
            tool_error_count: 0,
            tokens: TokenCounts::default(),
            retryable: false,
            error_code: None,
        }
    }

    #[test]
    fn provider_usage_is_normalized_to_total_input() {
        let usage = Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: Some(100),
            cache_creation_input_tokens: Some(20),
            reasoning_tokens: Some(2),
        };
        let counts = TokenCounts::from(&usage);
        assert_eq!(counts.input, 130);
        assert_eq!(counts.total, 135);
        assert_eq!(counts.reasoning, 2);
    }

    #[test]
    fn expired_days_are_deleted() {
        let (_dir, store) = store();
        let old = day_start(USAGE_RETENTION_DAYS + 3);
        let recent = day_start(2);
        // 绕开写入时的清理，先把过期文件留在目录里
        store
            .try_append(&UsageRow::Model(model(
                "a",
                "main_turn",
                "m",
                old + 1,
                tokens(1, 1),
            )))
            .unwrap();
        store
            .try_append(&UsageRow::Model(model(
                "a",
                "main_turn",
                "m",
                recent + 1,
                tokens(2, 2),
            )))
            .unwrap();
        assert_eq!(stored_days(&store).len(), 2);
        store.prune(now_ms() - USAGE_RETENTION_MS);
        assert_eq!(stored_days(&store), BTreeSet::from([recent / DAY_MS]));
    }

    #[test]
    fn the_first_write_of_a_day_prunes_expired_files() {
        let (_dir, store) = store();
        let old = day_start(USAGE_RETENTION_DAYS + 3);
        store
            .try_append(&UsageRow::Turn(turn("a", "completed", old + 1, 5)))
            .unwrap();
        store.record_turn(turn("a", "completed", now_ms(), 5));
        assert_eq!(
            stored_days(&store),
            BTreeSet::from([now_ms().div_euclid(DAY_MS)])
        );
    }

    #[test]
    fn an_unwritable_directory_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        fs::write(&blocker, "x").unwrap();
        let store = UsageStore::new(blocker.join("usage"));
        store.record_turn(turn("a", "completed", now_ms(), 5));
        assert!(store.day_files().is_empty());
    }

    #[tokio::test]
    async fn the_tool_meter_forwards_events_and_records_durations() {
        let (_dir, store) = store();
        let store = Arc::new(store);
        let (downstream, mut received) = mpsc::channel(8);
        let (tx, task) = meter_tool_events(store.clone(), "s", downstream);
        tx.send(AgentEvent::ToolStarted {
            call_id: "c".into(),
            name: "Read".into(),
            summary: String::new(),
        })
        .await
        .unwrap();
        tx.send(AgentEvent::Warning {
            message: "kept".into(),
        })
        .await
        .unwrap();
        tx.send(AgentEvent::ToolFinished {
            call_id: "c".into(),
            ok: false,
            output: "boom".into(),
            file_diff: None,
            images: Vec::new(),
        })
        .await
        .unwrap();
        drop(tx);
        task.await.unwrap();
        assert!(matches!(
            received.recv().await,
            Some(AgentEvent::ToolStarted { .. })
        ));
        assert!(matches!(
            received.recv().await,
            Some(AgentEvent::Warning { .. })
        ));
        assert!(matches!(
            received.recv().await,
            Some(AgentEvent::ToolFinished { .. })
        ));
        let (_, _, tools) = store.recorded();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "Read");
        assert_eq!(tools[0].status, "error");
    }
}
