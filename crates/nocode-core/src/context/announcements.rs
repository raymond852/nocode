//! 上下文公告：指令、技能、环境、模型、日期等作为隐藏提醒写进历史。
//!
//! 对应原 `core/src/runtime/methods/{context,context-refresh}.ts` 与
//! `core/src/context/sections/{request-user-context,skills}.ts`。公告是否发送只看历史，
//! 同一份历史同时负责恢复、去重和请求投影，所以恢复会话后请求前缀逐字节不变。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nocode_providers::{ContentBlock, Message};
use nocode_tools::read_state::ReadFileEntry;
use nocode_tools::SessionState;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use super::agents_md::{self, InstructionSource};
use super::env_info::{self, EnvironmentAnnouncement, EnvironmentSnapshot};
use super::git_snapshot::{self, GitContext};
use crate::memories;
use crate::reminders::{self, reminder_body, reminder_message, wrap_reminder};
use crate::session::Session;

const INSTRUCTIONS_HEADER: &str = "Codebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.";

const AGENT_INITIAL_HEADING: &str = "Available agent types for the Agent tool:";
const AGENT_ADDED_HEADING: &str = "New agent types are now available for the Agent tool:";
const AGENT_REMOVED_HEADING: &str = "The following agent types are no longer available:";
const AGENT_AMBIENT_CONTEXT_NOTE: &str = "This is ambient context — do not narrate it to the user unless they ask or it is directly relevant to their request.";
const AGENT_CONCURRENCY_NOTE: &str = "When you launch multiple agents for independent work, send them in a single message with multiple tool uses so they run concurrently.";

pub const OUTPUT_STYLE_RESET_REMINDER: &str =
    "The output style was reset to the default. Respond in your usual style.";

/// 启用中的 output style。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputStyle {
    pub name: String,
    pub prompt: String,
}

impl OutputStyle {
    fn is_active(&self) -> bool {
        !self.prompt.trim().is_empty()
    }
}

/// 一种可用的 agent 类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentListing {
    pub name: String,
    /// 列表里的一行：`- name: description (Tools: ...)`。
    pub line: String,
}

impl AgentListing {
    pub fn new(name: &str, description: &str, tools: Option<&[String]>) -> Self {
        let tools = tools
            .filter(|tools| !tools.is_empty())
            .map(|tools| format!(" (Tools: {})", tools.join(", ")))
            .unwrap_or_default();
        Self {
            name: name.to_string(),
            line: format!("- {name}: {description}{tools}"),
        }
    }
}

/// 组装 agent 时确定、会话之间共享的公告配置。
#[derive(Debug, Clone, Default)]
pub struct ContextConfig {
    /// 模型身份公告里的 provider 名。
    pub provider: String,
    /// 项目记忆目录；None 时没有 Memory 段与索引。
    pub memory_root: Option<PathBuf>,
    pub agents: Vec<AgentListing>,
    pub additional_directories: Vec<String>,
    pub custom_system_prompt: Option<String>,
    pub output_style: Option<OutputStyle>,
    /// 技能列表字符预算，缺省 20_000。
    pub skill_metadata_budget: Option<usize>,
    /// 不带 AGENTS.md 指令（`injectAgentsMd: false` 的子 agent，如内置 Explore）。
    pub omit_agents_md: bool,
    /// 只公告这些技能（写了 `skills` 的子 agent）；None 公告全部。
    pub allowed_skills: Option<Vec<String>>,
    /// 交互视图的数据根（`<根>/visualizations/<会话>/`）；None 时不公告视图目录。
    pub gen_ui_data_dir: Option<PathBuf>,
}

impl ContextConfig {
    pub fn active_output_style(&self) -> Option<&OutputStyle> {
        self.output_style.as_ref().filter(|style| style.is_active())
    }
}

/// 会话首次请求时读取的来源。指令、Memory 索引与技能在会话运行中不变，
/// 从磁盘恢复的会话按当前内容原位更新。
#[derive(Debug, Clone)]
pub struct ContextState {
    /// 指令公告正文（含 MEMORY.md）。
    pub context_prefix: Option<String>,
    pub skills_listing: Option<String>,
    pub has_skills: bool,
    /// 发现了启用的 visualize 技能：只有这时才公告交互视图目录。
    pub visualize_enabled: bool,
    /// 指令文件路径：内容已在上下文前缀里，压缩补回时排除。
    pub instruction_paths: Vec<PathBuf>,
    /// 前缀里那份 MEMORY.md 的读取记录：读取来源时和压缩之后写进工具的读取状态，
    /// 模型不必先 Read 就能改它。
    pub memory_index_read: Option<ReadFileEntry>,
    initial_environment: EnvironmentSnapshot,
    /// 新实例的第一次环境公告要重读一次是否在仓库：历史里的结论可能已过期。
    repository_recheck_pending: bool,
    /// 已确认不是仓库的目录，之后的窗口不再检查。
    non_git_directories: HashSet<PathBuf>,
}

/// 指令公告正文。
pub fn context_prefix_body(
    instructions: &[InstructionSource],
    memory: Option<(&Path, &str)>,
) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();
    let rendered: Vec<String> = instructions
        .iter()
        .filter_map(InstructionSource::render)
        .collect();
    if !rendered.is_empty() {
        sections.push(rendered.join("\n\n"));
    }
    if let Some((root, index)) = memory {
        let formatted = memories::format_project_memory_index_content(index);
        if !formatted.is_empty() {
            sections.push(format!(
                "Contents of {} (user's auto-memory, persists across conversations):\n\n{formatted}",
                root.join(memories::MEMORY_INDEX_FILE_NAME).display()
            ));
        }
    }
    if sections.is_empty() {
        return None;
    }
    Some(format!(
        "{INSTRUCTIONS_HEADER}\n\n{}",
        sections.join("\n\n")
    ))
}

impl ContextState {
    fn resolve(announcer: &Announcer<'_>) -> Self {
        let config = announcer.config;
        let instructions = if config.omit_agents_md {
            Vec::new()
        } else {
            agents_md::resolve_instructions(announcer.workspace)
        };
        let memory_root = config
            .memory_root
            .as_deref()
            .filter(|_| !announcer.subagent);
        // 公告和读取记录用同一次读取，两者看到的是同一个版本
        let memory_index = memory_root.and_then(|root| {
            // 目录预创建失败不阻断执行，实际写入时再报错
            let _ = std::fs::create_dir_all(root);
            memories::read_index_file(root).map(|file| (root, file))
        });
        let memory = memory_index
            .as_ref()
            .map(|(root, file)| (*root, file.content.as_str()));
        let mut skills = if announcer.has_tool("Skill") {
            crate::skills::discover(announcer.workspace)
        } else {
            Vec::new()
        };
        if let Some(allowed) = &config.allowed_skills {
            skills.retain(|skill| crate::skills::allowed_by(skill, allowed));
        }
        Self {
            context_prefix: context_prefix_body(&instructions, memory),
            memory_index_read: memory_index
                .as_ref()
                .and_then(|(root, file)| memories::index_read_entry(root, file)),
            skills_listing: crate::skills::listing(
                &skills,
                config
                    .skill_metadata_budget
                    .unwrap_or(crate::skills::DEFAULT_SKILL_METADATA_BUDGET),
            ),
            has_skills: !skills.is_empty(),
            visualize_enabled: skills
                .iter()
                .any(|skill| skill.matches(crate::gen_ui::SKILL_NAME)),
            instruction_paths: instructions
                .iter()
                .map(|source| source.file_path.clone())
                .collect(),
            initial_environment: env_info::detect_environment(
                &announcer.cwd,
                &config.additional_directories,
            ),
            repository_recheck_pending: true,
            non_git_directories: HashSet::new(),
        }
    }

    /// 已恢复的技能列表与指令公告按当前内容原位更新：内容不同就改，当前为空就删。
    /// 只改内存，磁盘记录只决定位置。否则模型看到旧的 MEMORY.md，读文件状态却是新的。
    pub(crate) fn refresh_restored(&self, messages: &mut Vec<Message>) {
        messages.retain_mut(|message| {
            let current = match message.meta.source.as_deref() {
                Some(reminders::SOURCE_CONTEXT_PREFIX) => self.context_prefix.as_deref(),
                Some(reminders::SOURCE_SKILLS_LISTING) => self.skills_listing.as_deref(),
                _ => return true,
            };
            let Some(body) = current else {
                return false;
            };
            let wrapped = wrap_reminder(body);
            if message.text() != wrapped {
                message.content = vec![ContentBlock::Text { text: wrapped }];
            }
            true
        });
    }
}

/// 历史里每种来源最近的一条提醒。
pub fn last_announced(messages: &[Message]) -> HashMap<&str, &Message> {
    let mut last = HashMap::new();
    for message in messages {
        if !reminders::is_attachment(message) {
            continue;
        }
        if let Some(source) = message.meta.source.as_deref() {
            last.insert(source, message);
        }
    }
    last
}

fn environment_of(message: &Message) -> Option<EnvironmentAnnouncement> {
    if message.meta.source.as_deref() != Some(reminders::SOURCE_ENVIRONMENT) {
        return None;
    }
    EnvironmentAnnouncement::from_data(message.meta.data.as_ref()?)
}

fn environment_message(content: &str, announcement: &EnvironmentAnnouncement) -> Message {
    reminder_message(reminders::SOURCE_ENVIRONMENT, content).with_data(announcement.to_data())
}

/// 输入附件和请求前公告的上下文。
#[derive(Debug, Clone)]
pub struct Announcer<'a> {
    pub config: &'a ContextConfig,
    pub model: &'a str,
    pub workspace: &'a Path,
    pub cwd: PathBuf,
    pub tool_names: Vec<String>,
    pub subagent: bool,
    /// 这个会话的工具状态：读取上下文来源时把前缀里的 MEMORY.md 记成读过。
    pub tool_state: Option<Arc<SessionState>>,
}

/// agent 列表增量：只记名字，用来算下一次差异。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentListingDelta {
    added_types: Vec<String>,
    added_lines: Vec<String>,
    removed_types: Vec<String>,
    is_initial: bool,
    show_concurrency_note: bool,
}

impl AgentListingDelta {
    fn body(&self) -> String {
        let mut sections = Vec::new();
        if !self.added_lines.is_empty() {
            let heading = if self.is_initial {
                AGENT_INITIAL_HEADING
            } else {
                AGENT_ADDED_HEADING
            };
            sections.push(format!("{heading}\n{}", self.added_lines.join("\n")));
        }
        if !self.removed_types.is_empty() {
            let removed: Vec<String> = self
                .removed_types
                .iter()
                .map(|name| format!("- {name}"))
                .collect();
            sections.push(format!("{AGENT_REMOVED_HEADING}\n{}", removed.join("\n")));
            sections.push(AGENT_AMBIENT_CONTEXT_NOTE.to_string());
        }
        if self.is_initial && self.show_concurrency_note {
            sections.push(AGENT_CONCURRENCY_NOTE.to_string());
        }
        sections.join("\n\n")
    }
}

/// 上一次宣告之后 agent 类型的增减；没有变化时不发。
pub fn agent_listing_message(agents: &[AgentListing], messages: &[Message]) -> Option<Message> {
    let mut announced: Vec<String> = Vec::new();
    for message in messages {
        if message.meta.source.as_deref() != Some(reminders::SOURCE_AGENT_LISTING) {
            continue;
        }
        let Some(delta) = message
            .meta
            .data
            .as_ref()
            .and_then(|data| data.get("agentListingDelta"))
            .and_then(|delta| serde_json::from_value::<AgentListingDelta>(delta.clone()).ok())
        else {
            continue;
        };
        for name in delta.added_types {
            if !announced.contains(&name) {
                announced.push(name);
            }
        }
        announced.retain(|name| !delta.removed_types.contains(name));
    }
    let mut added: Vec<&AgentListing> = agents
        .iter()
        .filter(|a| !announced.contains(&a.name))
        .collect();
    let mut removed_types: Vec<String> = announced
        .iter()
        .filter(|name| !agents.iter().any(|agent| agent.name == **name))
        .cloned()
        .collect();
    if added.is_empty() && removed_types.is_empty() {
        return None;
    }
    added.sort_by_key(|agent| agent.name.to_lowercase());
    removed_types.sort();
    let delta = AgentListingDelta {
        added_types: added.iter().map(|agent| agent.name.clone()).collect(),
        added_lines: added.iter().map(|agent| agent.line.clone()).collect(),
        removed_types,
        is_initial: announced.is_empty(),
        show_concurrency_note: true,
    };
    Some(
        reminder_message(reminders::SOURCE_AGENT_LISTING, &delta.body())
            .with_data(json!({ "agentListingDelta": delta })),
    )
}

/// 请求前公告读 Git 的时机。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOccasion {
    Request,
    Compaction,
}

impl Announcer<'_> {
    fn has_tool(&self, wanted: &str) -> bool {
        self.tool_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(wanted))
    }

    fn has_custom_prompt(&self) -> bool {
        self.config
            .custom_system_prompt
            .as_deref()
            .is_some_and(|prompt| !prompt.trim().is_empty())
    }

    fn model_identity(&self) -> String {
        env_info::model_identity(&self.config.provider, self.model)
    }

    /// 首次使用时读取来源；恢复的会话已有公告，按当前内容原位更新。
    pub fn ensure_state(&self, session: &mut Session) {
        if session.runtime.context.is_some() {
            return;
        }
        let state = ContextState::resolve(self);
        state.refresh_restored(&mut session.messages);
        // 前缀里有 MEMORY.md 全文：记成读过，模型不必先 Read 就能改它
        if let (Some(tools), Some(entry)) = (&self.tool_state, &state.memory_index_read) {
            tools
                .read_files
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set(entry.clone());
        }
        session.runtime.context = Some(state);
    }

    fn current_environment(
        &self,
        state: &mut ContextState,
        previous: Option<&EnvironmentSnapshot>,
    ) -> EnvironmentSnapshot {
        let baseline = previous.unwrap_or(&state.initial_environment);
        let directories = &self.config.additional_directories;
        if self.cwd.display().to_string() == baseline.cwd {
            let mut current = baseline.clone();
            current.additional_working_directories = directories.clone();
            if state.repository_recheck_pending {
                state.repository_recheck_pending = false;
                current.is_git_repository = git_snapshot::is_git_repository(&self.cwd);
            }
            return current;
        }
        // 新目录的仓库属性必须重新探测
        state.repository_recheck_pending = false;
        env_info::detect_environment(&self.cwd, directories)
    }

    /// 本会话的交互视图目录（建好才公告）：子 agent、没有 visualize 技能或没配数据根时没有。
    fn visualization_directory(&self, state: &ContextState, session_id: &str) -> Option<String> {
        if self.subagent || !state.visualize_enabled {
            return None;
        }
        let data_dir = self.config.gen_ui_data_dir.as_deref()?;
        crate::gen_ui::ensure_session_output_dir(data_dir, session_id)
            .map(|directory| directory.display().to_string())
    }

    /// 给定历史里没有技能列表时返回完整列表。
    fn skills_listing_message(
        &self,
        state: &ContextState,
        messages: &[Message],
    ) -> Option<Message> {
        let body = state.skills_listing.as_deref()?;
        (!last_announced(messages).contains_key(reminders::SOURCE_SKILLS_LISTING))
            .then(|| reminder_message(reminders::SOURCE_SKILLS_LISTING, body))
    }

    fn agent_listing(&self, messages: &[Message]) -> Option<Message> {
        if !self.has_tool("Agent") {
            return None;
        }
        agent_listing_message(&self.config.agents, messages)
    }

    /// 输入附件里排在提醒之前的部分：环境 → 模型 → output style 指令 → agent 列表 → 技能。
    pub fn input_announcements(&self, session: &mut Session) -> Vec<Message> {
        self.ensure_state(session);
        let Session {
            id,
            messages,
            runtime,
            ..
        } = session;
        let Some(state) = runtime.context.as_mut() else {
            return Vec::new();
        };
        let last = last_announced(messages);
        let mut out = Vec::new();

        let previous = last
            .get(reminders::SOURCE_ENVIRONMENT)
            .and_then(|message| environment_of(message))
            .map(|announcement| announcement.snapshot);
        let has_full_block = messages
            .iter()
            .filter_map(environment_of)
            .any(|announcement| announcement.full);
        let mut snapshot = self.current_environment(state, previous.as_ref());
        snapshot.visualization_directory = self.visualization_directory(state, id);
        if let Some((content, announcement)) =
            env_info::environment_announcement(&snapshot, previous.as_ref(), has_full_block)
        {
            out.push(environment_message(&content, &announcement));
        }

        let identity = wrap_reminder(&self.model_identity());
        if last
            .get(reminders::SOURCE_MODEL)
            .map(|message| message.text())
            != Some(identity)
        {
            out.push(reminder_message(
                reminders::SOURCE_MODEL,
                &self.model_identity(),
            ));
        }

        // output style 只对主线程宣告：内容变了才宣告，清除时宣告一次重置
        if !self.subagent {
            let previous = last
                .get(reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS)
                .and_then(|message| reminder_body(message));
            let instructions = self
                .config
                .active_output_style()
                .map(|style| format!("# Output Style: {}\n{}", style.name, style.prompt.trim()))
                .or_else(|| {
                    previous
                        .as_ref()
                        .map(|_| OUTPUT_STYLE_RESET_REMINDER.to_string())
                });
            if let Some(instructions) = instructions.filter(|body| Some(body) != previous.as_ref())
            {
                out.push(reminder_message(
                    reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS,
                    &instructions,
                ));
            }
        }

        out.extend(self.agent_listing(messages));
        out.extend(self.skills_listing_message(state, messages));
        out
    }

    /// 压缩附件里的 agent 列表和技能列表：保留段没有时补回。
    pub fn compact_listings(&self, session: &Session, kept: &[Message]) -> Vec<Message> {
        let mut out: Vec<Message> = self.agent_listing(kept).into_iter().collect();
        if let Some(state) = session.runtime.context.as_ref() {
            out.extend(self.skills_listing_message(state, kept));
        }
        out
    }

    /// 压缩重述环境、模型与 output style 指令：保留段已有完整环境块或同类公告时不重复；
    /// 否则取压缩前最近一次公告。历史里没有时不重述，由下一次输入附件收集补上。
    /// 最近一次 output style 公告是重置时不重述。
    pub fn restate_after_compact(&self, pre_compact: &[Message], kept: &[Message]) -> Vec<Message> {
        let mut out = Vec::new();
        if !kept
            .iter()
            .filter_map(environment_of)
            .any(|announcement| announcement.full)
        {
            let snapshot = pre_compact.iter().filter_map(environment_of).next_back();
            let restated = snapshot.and_then(|announcement| {
                env_info::environment_announcement(&announcement.snapshot, None, false)
            });
            if let Some((content, announcement)) = restated {
                out.push(environment_message(&content, &announcement));
            }
        }
        let before = last_announced(pre_compact);
        let after = last_announced(kept);
        if !after.contains_key(reminders::SOURCE_MODEL) {
            if let Some(body) = before
                .get(reminders::SOURCE_MODEL)
                .and_then(|message| reminder_body(message))
            {
                out.push(reminder_message(reminders::SOURCE_MODEL, &body));
            }
        }
        if !after.contains_key(reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS) {
            let latest = before
                .get(reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS)
                .and_then(|message| reminder_body(message))
                .filter(|body| body != OUTPUT_STYLE_RESET_REMINDER);
            if let Some(body) = latest {
                out.push(reminder_message(
                    reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS,
                    &body,
                ));
            }
        }
        out
    }

    /// 每次收集都产出、不去重的 output style 提醒。
    pub fn output_style_reminder(&self) -> Option<Message> {
        if self.subagent {
            return None;
        }
        let style = self.config.active_output_style()?;
        Some(reminder_message(
            reminders::SOURCE_OUTPUT_STYLE,
            &format!(
                "{} output style is active. Remember to follow the specific guidelines for this style.",
                style.name
            ),
        ))
    }

    /// Git 会话上下文每个窗口只决定一次，只看历史：已有 Git 公告就沿用；请求前已有日期公告
    /// 说明本窗口决定过；已确认不是仓库的目录不再检查。子 agent 与自定义 prompt 不带 Git。
    fn should_read_git(
        &self,
        state: &ContextState,
        messages: &[Message],
        occasion: GitOccasion,
    ) -> bool {
        if self.subagent || self.has_custom_prompt() {
            return false;
        }
        let last = last_announced(messages);
        if last.contains_key(reminders::SOURCE_SESSION_CONTEXT) {
            return false;
        }
        if occasion == GitOccasion::Request && last.contains_key(reminders::SOURCE_DATE) {
            return false;
        }
        !state.non_git_directories.contains(&self.cwd)
    }

    /// 读到的 Git 只进入公告；不是仓库时记住目录。
    fn session_context_message(
        &self,
        state: &mut ContextState,
        git: Option<GitContext>,
    ) -> Option<Message> {
        let git = git?;
        match env_info::git_session_context(&git) {
            Some(body) => Some(reminder_message(reminders::SOURCE_SESSION_CONTEXT, &body)),
            None => {
                state.non_git_directories.insert(self.cwd.clone());
                None
            }
        }
    }

    /// 请求前公告：instructions → session_context → date。
    /// 日期一律取运行时时钟，跨天 compact 后不会先宣告一次过期日期。
    pub fn request_announcements(
        &self,
        state: &ContextState,
        messages: &[Message],
        session_context: Option<Message>,
        today: &str,
    ) -> Vec<Message> {
        let last = last_announced(messages);
        let mut out = Vec::new();
        if !last.contains_key(reminders::SOURCE_CONTEXT_PREFIX) {
            if let Some(body) = state.context_prefix.as_deref() {
                out.push(reminder_message(reminders::SOURCE_CONTEXT_PREFIX, body));
            }
        }
        out.extend(session_context);
        let previous = last
            .get(reminders::SOURCE_DATE)
            .and_then(|message| reminder_body(message));
        let initial = env_info::current_date_line(today);
        let changed = reminders::date_change_reminder(today);
        if previous.as_deref() != Some(initial.as_str())
            && previous.as_deref() != Some(changed.as_str())
        {
            let body = if previous.is_some() { changed } else { initial };
            out.push(reminder_message(reminders::SOURCE_DATE, &body));
        }
        out
    }
}

/// 保留段非空时放在摘要之前的请求前公告，去掉保留段已有的来源；Git 按当前目录重读。
pub async fn compact_leading_announcements(
    session: &Arc<Mutex<Session>>,
    announcer: &Announcer<'_>,
    kept: &[Message],
) -> Vec<Message> {
    let needs_git =
        {
            let mut session = session.lock().await;
            announcer.ensure_state(&mut session);
            session.runtime.context.as_ref().is_some_and(|state| {
                announcer.should_read_git(state, kept, GitOccasion::Compaction)
            })
        };
    let git = if needs_git {
        read_git(announcer.cwd.clone()).await
    } else {
        None
    };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut session = session.lock().await;
    let Some(state) = session.runtime.context.as_mut() else {
        return Vec::new();
    };
    let session_context = announcer.session_context_message(state, git);
    let state = &*state;
    let last = last_announced(kept);
    announcer
        .request_announcements(state, kept, session_context, &today)
        .into_iter()
        .filter(|message| {
            !message
                .meta
                .source
                .as_deref()
                .is_some_and(|source| last.contains_key(source))
        })
        .collect()
}

/// 把请求前公告写进历史。Git 在锁外读取：卡住的仓库不能挡住其他前端读会话。
pub async fn append_request_announcements(
    session: &Arc<Mutex<Session>>,
    announcer: &Announcer<'_>,
) {
    let needs_git = {
        let mut session = session.lock().await;
        announcer.ensure_state(&mut session);
        let Session {
            messages, runtime, ..
        } = &*session;
        runtime
            .context
            .as_ref()
            .is_some_and(|state| announcer.should_read_git(state, messages, GitOccasion::Request))
    };
    let git = if needs_git {
        read_git(announcer.cwd.clone()).await
    } else {
        None
    };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut session = session.lock().await;
    let session = &mut *session;
    let Some(state) = session.runtime.context.as_mut() else {
        return;
    };
    let session_context = announcer.session_context_message(state, git);
    let state = &*state;
    let announcements =
        announcer.request_announcements(state, &session.messages, session_context, &today);
    for message in announcements {
        session.push(message);
    }
}

async fn read_git(cwd: PathBuf) -> Option<GitContext> {
    tokio::task::spawn_blocking(move || git_snapshot::resolve_git_snapshot(&cwd))
        .await
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::agents_md::InstructionScope;
    use crate::skills::SkillEntry;
    use nocode_providers::Role;

    fn skill(name: &str, description: &str, when: Option<&str>) -> SkillEntry {
        SkillEntry {
            name: name.into(),
            description: description.into(),
            when_to_use: when.map(str::to_string),
            path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
            ..Default::default()
        }
    }

    fn instruction(scope: InstructionScope, path: &str, content: &str) -> InstructionSource {
        InstructionSource {
            scope,
            file_path: PathBuf::from(path),
            file_name: "AGENTS.md".into(),
            content: content.into(),
            truncated: false,
        }
    }

    fn session(dir: &Path) -> Session {
        Session::create_in(dir.to_path_buf(), None, "p".into(), "m".into())
    }

    fn announcer<'a>(config: &'a ContextConfig, root: &'a Path) -> Announcer<'a> {
        Announcer {
            config,
            model: "glm-5",
            workspace: root,
            cwd: root.to_path_buf(),
            tool_names: vec!["agent".into()],
            subagent: false,
            tool_state: None,
        }
    }

    fn sources(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .filter_map(|m| m.meta.source.as_deref())
            .collect()
    }

    #[test]
    fn context_prefix_lists_sources_and_memory_index() {
        let instructions = vec![
            instruction(
                InstructionScope::User,
                "/home/.nocode/AGENTS.md",
                "personal",
            ),
            instruction(InstructionScope::Workspace, "/repo/AGENTS.md", "project"),
        ];
        let body = context_prefix_body(
            &instructions,
            Some((Path::new("/mem"), "- [A](a.md) — hook\n")),
        )
        .unwrap();
        assert_eq!(
            body,
            "Codebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.\n\nContents of /home/.nocode/AGENTS.md (user's private global instructions for all projects):\n\npersonal\n\nContents of /repo/AGENTS.md (project instructions, checked into the codebase):\n\nproject\n\nContents of /mem/MEMORY.md (user's auto-memory, persists across conversations):\n\n- [A](a.md) — hook"
        );
        assert_eq!(
            context_prefix_body(&[], Some((Path::new("/mem"), "  "))),
            None
        );
    }

    #[test]
    fn skills_listing_sorts_and_caps_descriptions() {
        let long = "d".repeat(300);
        let skills = vec![
            skill("zeta", &long, None),
            skill("alpha", "short", Some("when asked")),
        ];
        let body = crate::skills::listing(&skills, 20_000).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines[0],
            "The following skills are available for use with the Skill tool:"
        );
        assert_eq!(lines[1], "");
        assert_eq!(
            lines[2],
            "- alpha: short - when asked (file: /skills/alpha/SKILL.md)"
        );
        assert!(
            lines[3].starts_with(&format!("- zeta: {}... (file:", "d".repeat(249))),
            "{}",
            lines[3]
        );
        assert_eq!(crate::skills::listing(&[], 20_000), None);
    }

    #[test]
    fn skills_listing_falls_back_to_names_over_budget() {
        let skills = vec![skill("alpha", "a long description", None)];
        assert_eq!(
            crate::skills::listing(&skills, 10).unwrap(),
            "The following skills are available for use with the Skill tool:\n\n- alpha (file: /skills/alpha/SKILL.md)"
        );
    }

    #[test]
    fn agent_listing_announces_changes_only() {
        let explore = AgentListing::new("Explore", "read only", Some(&["read".to_string()]));
        let general = AgentListing::new("general-purpose", "general", None);
        assert_eq!(explore.line, "- Explore: read only (Tools: read)");
        let agents = vec![general.clone(), explore.clone()];

        let first = agent_listing_message(&agents, &[]).unwrap();
        let body = reminder_body(&first).unwrap();
        assert!(body.starts_with("Available agent types for the Agent tool:\n- Explore: read only (Tools: read)\n- general-purpose: general"), "{body}");
        assert!(body.ends_with(AGENT_CONCURRENCY_NOTE));

        let history = vec![first];
        assert!(agent_listing_message(&agents, &history).is_none());

        let next = vec![explore.clone(), AgentListing::new("Review", "review", None)];
        let delta = agent_listing_message(&next, &history).unwrap();
        assert_eq!(
            reminder_body(&delta).unwrap(),
            format!(
                "New agent types are now available for the Agent tool:\n- Review: review\n\nThe following agent types are no longer available:\n- general-purpose\n\n{AGENT_AMBIENT_CONTEXT_NOTE}"
            )
        );
    }

    #[test]
    fn input_announcements_keep_their_order_and_do_not_repeat() {
        let root = tempfile::tempdir().unwrap();
        let config = ContextConfig {
            provider: "zai".into(),
            agents: vec![AgentListing::new("Explore", "read only", None)],
            output_style: Some(OutputStyle {
                name: "Terse".into(),
                prompt: "Be terse.".into(),
            }),
            ..Default::default()
        };
        let announcer = announcer(&config, root.path());
        let mut session = session(root.path());
        let first = announcer.input_announcements(&mut session);
        assert_eq!(
            sources(&first),
            vec![
                reminders::SOURCE_ENVIRONMENT,
                reminders::SOURCE_MODEL,
                reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS,
                reminders::SOURCE_AGENT_LISTING,
            ]
        );
        assert_eq!(
            reminder_body(&first[2]).unwrap(),
            "# Output Style: Terse\nBe terse."
        );
        for message in first {
            session.push(message);
        }
        assert!(announcer.input_announcements(&mut session).is_empty());
        assert_eq!(
            reminder_body(&announcer.output_style_reminder().unwrap()).unwrap(),
            "Terse output style is active. Remember to follow the specific guidelines for this style."
        );
    }

    #[test]
    fn skills_are_announced_only_while_the_skill_tool_is_registered() {
        let root = tempfile::tempdir().unwrap();
        let skill_dir = root.path().join(".nocode/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: does the demo\n---\nbody\n",
        )
        .unwrap();
        let config = ContextConfig::default();
        let mut without_tool = session(root.path());
        assert!(
            !sources(&announcer(&config, root.path()).input_announcements(&mut without_tool))
                .contains(&reminders::SOURCE_SKILLS_LISTING)
        );

        let mut with_tool = announcer(&config, root.path());
        with_tool.tool_names.push("skill".into());
        let mut session = session(root.path());
        let messages = with_tool.input_announcements(&mut session);
        let listing = messages
            .iter()
            .find(|m| m.meta.source.as_deref() == Some(reminders::SOURCE_SKILLS_LISTING))
            .unwrap();
        assert!(reminder_body(listing)
            .unwrap()
            .contains("- demo: does the demo (file: "));
        assert!(session.runtime.context.as_ref().unwrap().has_skills);
    }

    #[test]
    fn visualization_directory_needs_the_visualize_skill_and_a_top_level_session() {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let skill_dir = root.path().join(".nocode/skills/visualize");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: visualize\ndescription: inline views\n---\nbody\n",
        )
        .unwrap();
        let config = ContextConfig {
            gen_ui_data_dir: Some(data.path().to_path_buf()),
            ..Default::default()
        };
        let environment = |announcer: &Announcer<'_>| {
            let mut session = session(root.path());
            let messages = announcer.input_announcements(&mut session);
            let block = messages
                .iter()
                .find(|m| m.meta.source.as_deref() == Some(reminders::SOURCE_ENVIRONMENT))
                .and_then(environment_of)
                .unwrap();
            (session.id, block.snapshot.visualization_directory)
        };

        let mut top = announcer(&config, root.path());
        top.tool_names.push("Skill".into());
        let (id, directory) = environment(&top);
        let expected = data.path().join("visualizations").join(&id);
        assert_eq!(directory, Some(expected.display().to_string()));
        assert!(expected.is_dir());

        let mut child = top.clone();
        child.subagent = true;
        assert_eq!(environment(&child).1, None);
        // 没有 Skill 工具就加载不了技能，不公告
        assert_eq!(environment(&announcer(&config, root.path())).1, None);
        let unconfigured = ContextConfig::default();
        let mut without_root = announcer(&unconfigured, root.path());
        without_root.tool_names.push("Skill".into());
        assert_eq!(environment(&without_root).1, None);
    }

    #[test]
    fn model_and_cwd_changes_are_announced_as_deltas() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let config = ContextConfig {
            provider: "zai".into(),
            ..Default::default()
        };
        let mut session = session(root.path());
        let first = announcer(&config, root.path());
        for message in first.input_announcements(&mut session) {
            session.push(message);
        }
        let mut moved = announcer(&config, root.path());
        moved.cwd = nested.clone();
        moved.model = "glm-6";
        let next = moved.input_announcements(&mut session);
        assert_eq!(
            sources(&next),
            vec![reminders::SOURCE_ENVIRONMENT, reminders::SOURCE_MODEL]
        );
        let body = reminder_body(&next[0]).unwrap();
        assert!(
            body.starts_with("# Environment update\n - Primary working directory: "),
            "{body}"
        );
        assert!(
            body.contains(&format!("(was {})", root.path().display())),
            "{body}"
        );
        assert_eq!(
            reminder_body(&next[1]).unwrap(),
            "You are powered by the model named zai/glm-6."
        );
    }

    #[test]
    fn clearing_the_output_style_is_announced_once() {
        let root = tempfile::tempdir().unwrap();
        let styled = ContextConfig {
            output_style: Some(OutputStyle {
                name: "Terse".into(),
                prompt: "Be terse.".into(),
            }),
            ..Default::default()
        };
        let plain = ContextConfig::default();
        let mut session = session(root.path());
        for message in announcer(&styled, root.path()).input_announcements(&mut session) {
            session.push(message);
        }
        let reset = announcer(&plain, root.path()).input_announcements(&mut session);
        let reset: Vec<Message> = reset
            .into_iter()
            .filter(|m| {
                m.meta.source.as_deref() == Some(reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS)
            })
            .collect();
        assert_eq!(reset.len(), 1);
        assert_eq!(
            reminder_body(&reset[0]).unwrap(),
            OUTPUT_STYLE_RESET_REMINDER
        );
        session.push(reset[0].clone());
        assert!(
            announcer(&plain, root.path())
                .input_announcements(&mut session)
                .iter()
                .all(|m| m.meta.source.as_deref()
                    != Some(reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS))
        );
    }

    fn state(prefix: Option<&str>) -> ContextState {
        ContextState {
            context_prefix: prefix.map(str::to_string),
            skills_listing: None,
            has_skills: false,
            visualize_enabled: false,
            instruction_paths: Vec::new(),
            memory_index_read: None,
            initial_environment: env_info::detect_environment(Path::new("/"), &[]),
            repository_recheck_pending: false,
            non_git_directories: HashSet::new(),
        }
    }

    #[test]
    fn request_announcements_dedupe_against_history() {
        let root = tempfile::tempdir().unwrap();
        let config = ContextConfig::default();
        let announcer = announcer(&config, root.path());
        let state = state(Some("rules"));

        let first = announcer.request_announcements(&state, &[], None, "2026-11-02");
        assert_eq!(
            sources(&first),
            vec![reminders::SOURCE_CONTEXT_PREFIX, reminders::SOURCE_DATE]
        );
        assert_eq!(
            reminder_body(&first[1]).unwrap(),
            "Today's date is 2026-11-02."
        );
        assert!(announcer
            .request_announcements(&state, &first, None, "2026-11-02")
            .is_empty());

        let next = announcer.request_announcements(&state, &first, None, "2026-11-03");
        assert_eq!(sources(&next), vec![reminders::SOURCE_DATE]);
        assert_eq!(
            reminder_body(&next[0]).unwrap(),
            "The date has changed. Today's date is now 2026-11-03. No need to announce the new date — the user's own clock shows it."
        );
        let mut history = first;
        history.extend(next);
        assert!(announcer
            .request_announcements(&state, &history, None, "2026-11-03")
            .is_empty());
    }

    #[test]
    fn git_is_decided_once_per_window() {
        let root = tempfile::tempdir().unwrap();
        let config = ContextConfig::default();
        let announcer = announcer(&config, root.path());
        let mut state = state(None);
        assert!(announcer.should_read_git(&state, &[], GitOccasion::Request));

        // 本窗口已有日期公告：决定过了，什么都不读
        let dated = vec![reminder_message(reminders::SOURCE_DATE, "d")];
        assert!(!announcer.should_read_git(&state, &dated, GitOccasion::Request));
        assert!(announcer.should_read_git(&state, &dated, GitOccasion::Compaction));

        let git = vec![reminder_message(reminders::SOURCE_SESSION_CONTEXT, "g")];
        assert!(!announcer.should_read_git(&state, &git, GitOccasion::Compaction));

        // 不是仓库的目录记住，之后的窗口不再检查
        assert!(announcer
            .session_context_message(&mut state, Some(GitContext::default()))
            .is_none());
        assert!(!announcer.should_read_git(&state, &[], GitOccasion::Request));
    }

    #[test]
    fn custom_prompt_and_subagents_skip_git() {
        let root = tempfile::tempdir().unwrap();
        let config = ContextConfig {
            custom_system_prompt: Some("custom".into()),
            ..Default::default()
        };
        let state = state(None);
        assert!(!announcer(&config, root.path()).should_read_git(
            &state,
            &[],
            GitOccasion::Request
        ));
        let plain = ContextConfig::default();
        let mut child = announcer(&plain, root.path());
        child.subagent = true;
        assert!(!child.should_read_git(&state, &[], GitOccasion::Request));
    }

    #[tokio::test]
    async fn repository_context_is_announced_once_before_the_date() {
        let root = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q", "-b", "trunk"])
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(init.status.success());
        let config = ContextConfig::default();
        let announcer = announcer(&config, root.path());
        let dir = root.path().join("sessions");
        let session = Arc::new(Mutex::new(Session::create_in(
            dir,
            None,
            "p".into(),
            "m".into(),
        )));
        append_request_announcements(&session, &announcer).await;
        append_request_announcements(&session, &announcer).await;
        let session = session.lock().await;
        assert_eq!(
            sources(&session.messages),
            vec![reminders::SOURCE_SESSION_CONTEXT, reminders::SOURCE_DATE]
        );
        assert!(session.messages[0].text().contains("Current branch: trunk"));
    }

    #[test]
    fn compaction_restates_what_the_kept_tail_lacks() {
        let root = tempfile::tempdir().unwrap();
        let config = ContextConfig {
            provider: "zai".into(),
            output_style: Some(OutputStyle {
                name: "Terse".into(),
                prompt: "Be terse.".into(),
            }),
            ..Default::default()
        };
        let announcer = announcer(&config, root.path());
        let mut session = session(root.path());
        let announced = announcer.input_announcements(&mut session);

        let restated = announcer.restate_after_compact(&announced, &[]);
        assert_eq!(
            sources(&restated),
            vec![
                reminders::SOURCE_ENVIRONMENT,
                reminders::SOURCE_MODEL,
                reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS,
            ]
        );
        assert_eq!(environment_of(&restated[0]).unwrap().full, true);
        assert_eq!(restated[1].text(), announced[1].text());
        // 保留段都有：不重复
        assert!(announcer
            .restate_after_compact(&announced, &announced)
            .is_empty());
        // 历史里没有：不重述
        assert!(announcer.restate_after_compact(&[], &[]).is_empty());
    }

    #[test]
    fn output_style_reset_is_not_restated() {
        let root = tempfile::tempdir().unwrap();
        let config = ContextConfig::default();
        let announcer = announcer(&config, root.path());
        let reset = vec![reminder_message(
            reminders::SOURCE_OUTPUT_STYLE_INSTRUCTIONS,
            OUTPUT_STYLE_RESET_REMINDER,
        )];
        assert!(announcer.restate_after_compact(&reset, &[]).is_empty());
    }

    #[tokio::test]
    async fn leading_announcements_skip_sources_the_kept_tail_has() {
        let root = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q", "-b", "trunk"])
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(init.status.success());
        let config = ContextConfig::default();
        let announcer = announcer(&config, root.path());
        let dir = root.path().join("sessions");
        let session = Arc::new(Mutex::new(Session::create_in(
            dir,
            None,
            "p".into(),
            "m".into(),
        )));
        let kept = vec![reminder_message(
            reminders::SOURCE_DATE,
            "Today's date is 2026-01-01.",
        )];
        let leading = compact_leading_announcements(&session, &announcer, &kept).await;
        assert_eq!(sources(&leading), vec![reminders::SOURCE_SESSION_CONTEXT]);
    }

    #[test]
    fn restored_announcements_follow_current_content() {
        let mut messages = vec![
            reminder_message(reminders::SOURCE_CONTEXT_PREFIX, "old rules"),
            reminder_message(reminders::SOURCE_SKILLS_LISTING, "old skills"),
            Message::new(Role::User, vec![ContentBlock::Text { text: "hi".into() }]),
        ];
        state(Some("new rules")).refresh_restored(&mut messages);
        assert_eq!(messages.len(), 2, "empty listing is withdrawn");
        assert_eq!(reminder_body(&messages[0]).unwrap(), "new rules");
        assert_eq!(messages[1].text(), "hi");
    }
}
