//! 工具执行上下文与结果。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nocode_providers::NetworkConfig;
use tokio_util::sync::CancellationToken;

use crate::interaction::UserInteraction;
use crate::read_state::{ReadFileEntry, ReadFileState};
use crate::secondary::SecondaryModel;
use crate::session_context::SessionHistory;
use crate::tasks::TaskRegistry;
use crate::todo::TodoItem;
use crate::traits::DeferredToolSpec;
use crate::webfetch::FetchCache;

/// 工具运行中的进度（原版 `ToolCallProgress`）：Bash 的输出尾窗，MCP 的 `notifications/progress`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolProgress {
    pub elapsed_ms: Option<u64>,
    pub progress: Option<f64>,
    pub total: Option<f64>,
    pub message: Option<String>,
    pub output_tail: Option<String>,
}

/// 单次调用的进度出口，调用 id 已经绑好。进度可以丢，出口满了就丢掉这一条。
#[derive(Clone)]
pub struct ProgressSink(Arc<dyn Fn(ToolProgress) + Send + Sync>);

impl ProgressSink {
    pub fn new(report: impl Fn(ToolProgress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(report))
    }

    pub fn report(&self, progress: ToolProgress) {
        (self.0)(progress);
    }
}

impl fmt::Debug for ProgressSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProgressSink")
    }
}

/// 工具产出的媒体（base64 原文）：图片，以及 Read 带回的 PDF、视频，看 `media_type` 区分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolImage {
    pub media_type: String,
    pub data: String,
}

/// 单次工具执行结果。
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    /// 随结果回传给模型的媒体（Read 的图片、PDF、视频，Bash 图片输出，MCP image 内容）。
    pub images: Vec<ToolImage>,
    /// 工具已自行限长，结果预算不再二次截断或落盘。
    pub bounded: bool,
    /// 完整输出已在磁盘上的位置（Bash 输出文件等），截断说明里引用。
    pub artifact_path: Option<String>,
    /// 这个结果要结束本轮的工具循环：同批后面的调用取消，模型只剩一次纯文本回复。
    pub stop_turn: bool,
}

impl ToolOutcome {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
            images: Vec::new(),
            bounded: false,
            artifact_path: None,
            stop_turn: false,
        }
    }

    pub fn err(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            ..Self::ok(output)
        }
    }

    /// 工具自身的可恢复失败：模型收到 `<tool_use_error>` 信封，可据此修正后重试。
    pub fn failure(message: impl fmt::Display) -> Self {
        Self::err(format!("<tool_use_error>{message}</tool_use_error>"))
    }

    pub fn with_images(mut self, images: Vec<ToolImage>) -> Self {
        self.images = images;
        self
    }

    pub fn bounded(mut self) -> Self {
        self.bounded = true;
        self
    }

    pub fn with_artifact_path(mut self, path: impl Into<String>) -> Self {
        self.artifact_path = Some(path.into());
        self
    }

    pub fn with_stop_turn(mut self) -> Self {
        self.stop_turn = true;
        self
    }
}

/// 单个会话的工具状态：一个 [`ToolContext`] 服务多个会话，读取记录与待办不能串。
#[derive(Debug, Default)]
pub struct SessionState {
    pub read_files: Mutex<ReadFileState>,
    pub todos: Mutex<Vec<TodoItem>>,
    /// 已被 ToolSearch 发现、可以进后续请求的延迟工具名。
    pub loaded_tools: Mutex<HashSet<String>>,
}

impl SessionState {
    pub fn is_tool_loaded(&self, name: &str) -> bool {
        self.loaded_tools
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(name)
    }

    pub fn mark_tool_loaded(&self, name: &str) {
        self.loaded_tools
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string());
    }

    pub fn loaded_tools(&self) -> HashSet<String> {
        self.loaded_tools
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// 跨工具共享的会话级状态。Clone 共享 cwd；每轮用 [`ToolContext::for_turn`]
/// 派生一份带本轮取消令牌的上下文。
#[derive(Default, Clone)]
pub struct ToolContext {
    /// bash 的持久工作目录（`cd` 会更新它，其它工具以此为相对根）。
    pub cwd: Arc<Mutex<PathBuf>>,
    /// 工作区根。`cd` 不影响它，与 cwd 在组装时相同。
    pub workspace: PathBuf,
    /// 本轮取消令牌：用户停止时触发，长任务工具要响应它。
    pub cancel: CancellationToken,
    /// 当前会话 id（工具落盘产物、会话级状态用）。
    pub session_id: Option<String>,
    /// 本轮由哪个定时任务派发（Host 注入）。普通轮为 None，已绑定会话里用户自己的输入也是。
    pub automation_id: Option<String>,
    /// 当前工具调用 id（Bash 输出文件名、后台任务归属用）。
    pub tool_call_id: Option<String>,
    /// 当前调用的进度出口，见 [`ToolContext::report_progress`]。
    pub progress: Option<ProgressSink>,
    /// 子 agent 作用域：`isolated()` 打开，Bash 的 cwd 不再持久化。
    pub subagent_scope: bool,
    /// 后台任务登记簿。父子 agent 共享，子 agent 的后台命令父级也查得到。
    pub tasks: TaskRegistry,
    /// 前端交互（AskUserQuestion、计划模式），由 `build_agent` 从闸门取得；没有用户时为 None，
    /// 工具返回明确错误。
    pub interaction: Option<Arc<dyn UserInteraction>>,
    /// 副模型（WebFetch 摘要、WebSearch）；未接时工具退化或报错。
    pub secondary: Option<Arc<dyn SecondaryModel>>,
    /// 持久化会话的只读端口（ReadSessionContext）；未接时工具返回明确错误。
    pub session_history: Option<Arc<dyn SessionHistory>>,
    /// 存储根（`~/.nocode`）。None 时一律落在系统临时目录，保证测试碰不到用户目录。
    pub storage_dir: Option<PathBuf>,
    /// 记忆根目录：其下 `.md` 的写入带来源会话标记。
    pub memory_root: Option<PathBuf>,
    /// WebFetch 的会话无关缓存（15 分钟）。
    pub fetch_cache: FetchCache,
    /// 浏览器操作管理器（Chrome 扩展桥接）。未启用/未接入时浏览器工具返回明确错误。
    pub browser: Option<Arc<crate::browser::BrowserManager>>,
    /// 配置的网络出口：Bash 子进程环境和 WebFetch 用。
    pub network: NetworkConfig,
    /// 本次 agent 可搜索的延迟工具目录。`run_batch` 按实际工具集覆盖，子 agent
    /// 因此只搜得到自己范围内的 MCP 工具。
    pub deferred_tools: Arc<Vec<DeferredToolSpec>>,
    sessions: Arc<Mutex<HashMap<String, Arc<SessionState>>>>,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("cwd", &self.cwd)
            .field("workspace", &self.workspace)
            .field("session_id", &self.session_id)
            .field("subagent_scope", &self.subagent_scope)
            .field("has_interaction", &self.interaction.is_some())
            .field("has_secondary", &self.secondary.is_some())
            .field("storage_dir", &self.storage_dir)
            .field("has_browser", &self.browser.is_some())
            .field("deferred_tools", &self.deferred_tools.len())
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        Self {
            workspace: cwd.clone(),
            cwd: Arc::new(Mutex::new(cwd)),
            ..Default::default()
        }
    }

    /// 显式区分工作目录与工作区根（两者通常相同；cwd 仍可被 bash `cd` 改变）。
    pub fn with_workspace(cwd: impl Into<PathBuf>, workspace: impl Into<PathBuf>) -> Self {
        Self {
            cwd: Arc::new(Mutex::new(cwd.into())),
            workspace: workspace.into(),
            ..Default::default()
        }
    }

    /// 指定存储根（Bash 输出、shell 快照、结果产物都落在它下面）。
    pub fn with_storage_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.storage_dir = Some(dir.into());
        self
    }

    pub fn with_memory_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.memory_root = Some(root.into());
        self
    }

    pub fn with_network(mut self, network: NetworkConfig) -> Self {
        self.network = network;
        self
    }

    /// 接入前端交互。`build_agent` 用 `PermissionGate::interaction` 的返回值调用它。
    pub fn with_interaction(mut self, interaction: Arc<dyn UserInteraction>) -> Self {
        self.interaction = Some(interaction);
        self
    }

    /// 接入副模型。
    pub fn with_secondary(mut self, secondary: Arc<dyn SecondaryModel>) -> Self {
        self.secondary = Some(secondary);
        self
    }

    /// 接入浏览器操作管理器（`build_agent` 按配置调用）。
    pub fn with_browser(mut self, browser: Arc<crate::browser::BrowserManager>) -> Self {
        self.browser = Some(browser);
        self
    }

    /// 挂上持久化会话端口。
    pub fn with_session_history(mut self, history: Arc<dyn SessionHistory>) -> Self {
        self.session_history = Some(history);
        self
    }

    /// 本轮上下文：共享 cwd，换上本轮的取消令牌与会话 id。
    pub fn for_turn(&self, cancel: CancellationToken, session_id: Option<String>) -> Self {
        Self {
            cancel,
            session_id,
            ..self.clone()
        }
    }

    /// 标记本轮的定时任务身份。
    pub fn with_automation_id(mut self, automation_id: Option<String>) -> Self {
        self.automation_id = automation_id;
        self
    }

    /// 单次工具调用的上下文：共享本轮状态，带上调用 id 和独立的取消令牌。
    /// 子令牌在本轮取消时一起取消；单次超时只取消这一条调用。
    pub fn for_call(&self, tool_call_id: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.into()),
            cancel: self.cancel.child_token(),
            // 进度出口属于调用：子 agent 的调用不能报到父级那条 Agent 调用上
            progress: None,
            ..self.clone()
        }
    }

    /// 挂上本次调用的进度出口（`run_batch` 调用）。
    pub fn with_progress(mut self, sink: ProgressSink) -> Self {
        self.progress = Some(sink);
        self
    }

    /// 报一次进度；没挂出口（测试、子 agent 之外的直接调用）时什么都不做。
    pub fn report_progress(&self, progress: ToolProgress) {
        if let Some(sink) = &self.progress {
            sink.report(progress);
        }
    }

    /// 子 agent 的上下文：cwd 独立，父的 `cd` 与子的 `cd` 互不影响；读取记录与待办
    /// 也各管各的，子 agent 不能凭父级的 Read 直接 Edit。
    pub fn isolated(&self) -> Self {
        Self {
            cwd: Arc::new(Mutex::new(self.cwd())),
            subagent_scope: true,
            sessions: Arc::default(),
            ..self.clone()
        }
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_cwd(&self, cwd: PathBuf) {
        let mut guard = self.cwd.lock().unwrap_or_else(|p| p.into_inner());
        *guard = cwd;
    }

    /// 工作区根。
    pub fn workspace(&self) -> &PathBuf {
        &self.workspace
    }

    /// 本次 agent 的延迟工具目录（ToolSearch 用）。
    pub fn deferred_tools(&self) -> &[DeferredToolSpec] {
        &self.deferred_tools
    }

    pub fn with_deferred_tools(mut self, tools: Vec<DeferredToolSpec>) -> Self {
        self.deferred_tools = Arc::new(tools);
        self
    }

    /// 当前会话的工具状态。没有会话 id 时共用一份匿名状态。
    pub fn session(&self) -> Arc<SessionState> {
        let key = self.session_id.clone().unwrap_or_default();
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions
            .entry(key)
            .or_insert_with(|| Arc::new(self.restored_session_state()))
            .clone()
    }

    /// 新的会话状态：主会话从落盘的读取记录恢复，重启或换模型之后仍认得读过的文件。
    fn restored_session_state(&self) -> SessionState {
        let read_files = match self.persisted_session() {
            Some((root, id)) => ReadFileState::load(root, id),
            None => ReadFileState::default(),
        };
        SessionState {
            read_files: Mutex::new(read_files),
            ..Default::default()
        }
    }

    /// 读取记录落盘的位置。子 agent 和没有存储根的上下文只用内存。
    fn persisted_session(&self) -> Option<(&Path, &str)> {
        if self.subagent_scope {
            return None;
        }
        let id = self.session_id.as_deref().filter(|id| !id.is_empty())?;
        Some((self.storage_dir.as_deref()?, id))
    }

    /// 一轮结束时调用：把这个会话的读取记录写盘。
    pub fn save_read_state(&self) {
        let Some((root, id)) = self.persisted_session() else {
            return;
        };
        let state = self.session();
        let saved = state
            .read_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .save(root, id);
        if let Err(error) = saved {
            tracing::warn!("failed to save the read-file state of {id}: {error}");
        }
    }

    /// 压缩之后调用：读取记录只留补回进上下文的文件，并马上写盘（手动压缩不经过轮末落盘）。
    pub fn replace_read_state(&self, entries: Vec<ReadFileEntry>) {
        self.session()
            .read_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(entries);
        self.save_read_state();
    }

    /// 存储根；未配置时用系统临时目录下的固定子目录。
    pub fn storage_root(&self) -> PathBuf {
        self.storage_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("nocode-tools"))
    }

    /// 当前会话的结果产物目录。
    pub fn artifact_dir(&self) -> PathBuf {
        let session = self.session_id.as_deref().unwrap_or("unknown-session");
        self.storage_root()
            .join("cli")
            .join("tool-results")
            .join(crate::budget::sanitize(session))
    }

    /// 从存储根定位的便捷方法（shell 快照等跨会话目录）。
    pub fn storage_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.storage_root().join(relative)
    }
}
