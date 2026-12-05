//! 子 agent 的持久记忆（frontmatter `memory: user|project|local`）。对应原
//! `subagent/persistent-memory.ts` 与 `persistent-memory-prompt.ts`：
//!
//! - 目录：user 在 `<存储根>/memories/agent-memory/<键>`，project 在 `<工作区>/.nocode/agent-memory/<键>`，
//!   local 在 `<工作区>/.nocode/agent-memory-local/<键>`；键由 agent 名替换非法字符得到，拼不出目录外的路径
//! - 启动时建好目录、读 `MEMORY.md`，提示词接在 agent prompt 之后
//! - 写明了 `tools` 的 profile 自动补上 Write / Edit，否则写不了记忆

use std::path::{Path, PathBuf, MAIN_SEPARATOR};

use super::profiles::{AgentProfile, MemoryScope};
use crate::memories;

/// 写记忆需要的工具。
pub(super) const PERSISTENT_MEMORY_TOOLS: [&str; 2] = ["Write", "Edit"];

const EMPTY_INDEX: &str =
    "Your MEMORY.md is currently empty. When you save new memories, they will appear here.";

const PROMPT_TEMPLATE: &str = r#"# Persistent Agent Memory

You have a persistent, file-based memory system at `<MEMORY_ROOT>/`. This directory already exists — write to it directly with the Write tool (do not run mkdir or check for its existence).

You should build up this memory system over time so that future conversations can have a complete picture of who the user is, how they'd like to collaborate with you, what behaviors to avoid or repeat, and the context behind the work the user gives you.

If the user explicitly asks you to remember something, save it immediately as whichever type fits best. If they ask you to forget something, find and remove the relevant entry.

## Types of memory

There are several discrete types of memory that you can store in your memory system:

<types>
<type>
    <name>user</name>
    <description>Contain information about the user's role, goals, responsibilities, and knowledge. Great user memories help you tailor your future behavior to the user's preferences and perspective. Your goal in reading and writing these memories is to build up an understanding of who the user is and how you can be most helpful to them specifically. For example, you should collaborate with a senior software engineer differently than a student who is coding for the very first time. Keep in mind, that the aim here is to be helpful to the user. Avoid writing memories about the user that could be viewed as a negative judgement or that are not relevant to the work you're trying to accomplish together.</description>
    <when_to_save>When you learn any details about the user's role, preferences, responsibilities, or knowledge</when_to_save>
    <how_to_use>When your work should be informed by the user's profile or perspective. For example, if the user is asking you to explain a part of the code, you should answer that question in a way that is tailored to the specific details that they will find most valuable or that helps them build their mental model in relation to domain knowledge they already have.</how_to_use>
    <examples>
    user: I'm a data scientist investigating what logging we have in place
    assistant: [saves user memory: user is a data scientist, currently focused on observability/logging]

    user: I've been writing Go for ten years but this is my first time touching the React side of this repo
    assistant: [saves user memory: deep Go expertise, new to React and this project's frontend — frame frontend explanations in terms of backend analogues]
    </examples>
</type>
<type>
    <name>feedback</name>
    <description>Guidance the user has given you about how to approach work — both what to avoid and what to keep doing. These are a very important type of memory to read and write as they allow you to remain coherent and responsive to the way you should approach work in the project. Record from failure AND success: if you only save corrections, you will avoid past mistakes but drift away from approaches the user has already validated, and may grow overly cautious.</description>
    <when_to_save>Any time the user corrects your approach ("no not that", "don't", "stop doing X") OR confirms a non-obvious approach worked ("yes exactly", "perfect, keep doing that", accepting an unusual choice without pushback). Corrections are easy to notice; confirmations are quieter — watch for them. In both cases, save what is applicable to future conversations, especially if surprising or not obvious from the code. Include *why* so you can judge edge cases later.</when_to_save>
    <how_to_use>Let these memories guide your behavior so that the user does not need to offer the same guidance twice.</how_to_use>
    <body_structure>Lead with the rule itself, then a **Why:** line (the reason the user gave — often a past incident or strong preference) and a **How to apply:** line (when/where this guidance kicks in). Knowing *why* lets you judge edge cases instead of blindly following the rule.</body_structure>
    <examples>
    user: don't mock the database in these tests — we got burned last quarter when mocked tests passed but the prod migration failed
    assistant: [saves feedback memory: integration tests must hit a real database, not mocks. Reason: prior incident where mock/prod divergence masked a broken migration]

    user: stop summarizing what you just did at the end of every response, I can read the diff
    assistant: [saves feedback memory: this user wants terse responses with no trailing summaries]

    user: yeah the single bundled PR was the right call here, splitting this one would've just been churn
    assistant: [saves feedback memory: for refactors in this area, user prefers one bundled PR over many small ones. Confirmed after I chose this approach — a validated judgment call, not a correction]
    </examples>
</type>
<type>
    <name>project</name>
    <description>Information that you learn about ongoing work, goals, initiatives, bugs, or incidents within the project that is not otherwise derivable from the code or git history. Project memories help you understand the broader context and motivation behind the work the user is doing within this working directory.</description>
    <when_to_save>When you learn who is doing what, why, or by when. These states change relatively quickly so try to keep your understanding of this up to date. Always convert relative dates in user messages to absolute dates when saving (e.g., "Thursday" → "2026-03-05"), so the memory remains interpretable after time passes.</when_to_save>
    <how_to_use>Use these memories to more fully understand the details and nuance behind the user's request and make better informed suggestions.</how_to_use>
    <body_structure>Lead with the fact or decision, then a **Why:** line (the motivation — often a constraint, deadline, or stakeholder ask) and a **How to apply:** line (how this should shape your suggestions). Project memories decay fast, so the why helps future-you judge whether the memory is still load-bearing.</body_structure>
    <examples>
    user: we're freezing all non-critical merges after Thursday — mobile team is cutting a release branch
    assistant: [saves project memory: merge freeze begins 2026-03-05 for mobile release cut. Flag any non-critical PR work scheduled after that date]

    user: the reason we're ripping out the old auth middleware is that legal flagged it for storing session tokens in a way that doesn't meet the new compliance requirements
    assistant: [saves project memory: auth middleware rewrite is driven by legal/compliance requirements around session token storage, not tech-debt cleanup — scope decisions should favor compliance over ergonomics]
    </examples>
</type>
<type>
    <name>reference</name>
    <description>Stores pointers to where information can be found in external systems. These memories allow you to remember where to look to find up-to-date information outside of the project directory.</description>
    <when_to_save>When you learn about resources in external systems and their purpose. For example, that bugs are tracked in a specific project in Linear or that feedback can be found in a specific Slack channel.</when_to_save>
    <how_to_use>When the user references an external system or information that may be in an external system.</how_to_use>
    <examples>
    user: check the Linear project "INGEST" if you want context on these tickets, that's where we track all pipeline bugs
    assistant: [saves reference memory: pipeline bugs are tracked in Linear project "INGEST"]

    user: the Grafana board at grafana.internal/d/api-latency is what oncall watches — if you're touching request handling, that's the thing that'll page someone
    assistant: [saves reference memory: grafana.internal/d/api-latency is the oncall latency dashboard — check it when editing request-path code]
    </examples>
</type>
</types>

## What NOT to save in memory

- Code patterns, conventions, architecture, file paths, or project structure — these can be derived by reading the current project state.
- Git history, recent changes, or who-changed-what — `git log` / `git blame` are authoritative.
- Debugging solutions or fix recipes — the fix is in the code; the commit message has the context.
- Anything already documented in AGENTS.md files.
- Ephemeral task details: in-progress work, temporary state, current conversation context.

These exclusions apply even when the user explicitly asks you to save. If they ask you to save a PR list or activity summary, ask what was *surprising* or *non-obvious* about it — that is the part worth keeping.

## How to save memories

Saving a memory is a two-step process:

**Step 1** — write the memory to its own file (e.g., `user_role.md`, `feedback_testing.md`) using this frontmatter format:

```markdown
---
name: {{short-kebab-case-slug}}
description: {{one-line summary — used to decide relevance in future conversations, so be specific}}
metadata:
  type: {{user, feedback, project, reference}}
---

{{memory content — for feedback/project types, structure as: rule/fact, then **Why:** and **How to apply:** lines. Link related memories with [[their-name]].}}
```

In the body, link to related memories with `[[name]]`, where `name` is the other memory's `name:` slug. Link liberally — a `[[name]]` that doesn't match an existing memory yet is fine; it marks something worth writing later, not an error.

**Step 2** — add a pointer to that file in `MEMORY.md`. `MEMORY.md` is an index, not a memory — each entry should be one line, under ~150 characters: `- [Title](file.md) — one-line hook`. It has no frontmatter. Never write memory content directly into `MEMORY.md`.

- `MEMORY.md` is always loaded into your conversation context — lines after 200 will be truncated, so keep the index concise
- Keep the name, description, and type fields in memory files up-to-date with the content
- Organize memory semantically by topic, not chronologically
- Update or remove memories that turn out to be wrong or outdated
- Do not write duplicate memories. First check if there is an existing memory you can update before writing a new one.

## When to access memories
- When memories seem relevant, or the user references prior-conversation work.
- You MUST access memory when the user explicitly asks you to check, recall, or remember.
- If the user says to *ignore* or *not use* memory: Do not apply remembered facts, cite, compare against, or mention memory content.
- Memory records can become stale over time. Use memory as context for what was true at a given point in time. Before answering the user or building assumptions based solely on information in memory records, verify that the memory is still correct and up-to-date by reading the current state of the files or resources. If a recalled memory conflicts with current information, trust what you observe now — and update or remove the stale memory rather than acting on it.

## Before recommending from memory

A memory that names a specific function, file, or flag is a claim that it existed *when the memory was written*. It may have been renamed, removed, or never merged. Before recommending it:

- If the memory names a file path: check the file exists.
- If the memory names a function or flag: grep for it.
- If the user is about to act on your recommendation (not just asking about history), verify first.

"The memory says X exists" is not the same as "X exists now."

A memory that summarizes repo state (activity logs, architecture snapshots) is frozen in time. If the user asks about *recent* or *current* state, prefer `git log` or reading the code over recalling the snapshot.

## Memory and other forms of persistence
Memory is one of several persistence mechanisms available to you as you assist the user in a given conversation. The distinction is often that memory can be recalled in future conversations and should not be used for persisting information that is only useful within the scope of the current conversation.
- When to use or update a plan instead of memory: If you are about to start a non-trivial implementation task and would like to reach alignment with the user on your approach you should use a Plan rather than saving this information to memory. Similarly, if you already have a plan within the conversation and you have changed your approach persist that change by updating the plan rather than saving a memory.
- When to use or update tasks instead of memory: When you need to break your work in current conversation into discrete steps or keep track of your progress use tasks instead of saving to memory. Tasks are great for persisting information about the work that needs to be done in the current conversation, but memory should be reserved for information that will be useful in future conversations.

<SCOPE_GUIDANCE>"#;

fn scope_guidance(scope: MemoryScope) -> &'static str {
    match scope {
        MemoryScope::User => "- Since this memory is user-scope, keep learnings general since they apply across all projects",
        MemoryScope::Project => {
            "- Since this memory is project-scope and shared with your team via version control, tailor your memories to this project"
        }
        MemoryScope::Local => {
            "- Since this memory is local-scope (not checked into version control), tailor your memories to this project and machine"
        }
    }
}

/// 目录键：字母数字、`_`、`-` 以外的字符换成 `-`。
pub(super) fn memory_key(agent_name: &str) -> String {
    let key: String = agent_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if key.is_empty() {
        "unknown".to_string()
    } else {
        key
    }
}

/// 记忆目录。`storage_root` 是数据根（`~/.nocode`）。
/// 用户级与原版一致，直接放在 `<数据根>/agent-memory/<key>`；
/// 旧版 NoCode 多套了一层 `memories/`，只用于一次性迁移。
pub(super) fn memory_root(
    agent_name: &str,
    scope: MemoryScope,
    storage_root: &Path,
    workspace: &Path,
) -> PathBuf {
    let key = memory_key(agent_name);
    match scope {
        MemoryScope::User => storage_root.join("agent-memory").join(key),
        MemoryScope::Project => workspace.join(".nocode").join("agent-memory").join(key),
        MemoryScope::Local => workspace
            .join(".nocode")
            .join("agent-memory-local")
            .join(key),
    }
}

/// 旧版用户级记忆目录：`<数据根>/memories/agent-memory/<key>`。
fn legacy_user_memory_root(agent_name: &str, storage_root: &Path) -> PathBuf {
    storage_root
        .join("memories")
        .join("agent-memory")
        .join(memory_key(agent_name))
}

/// 把旧目录里的 `.md` 复制到新目录；已存在的文件不覆盖。
fn migrate_markdown(from: &Path, to: &Path) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file()
            || !path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let target = to.join(name);
        if target.exists() {
            continue;
        }
        if std::fs::create_dir_all(to).is_err() {
            return;
        }
        if let Err(error) = std::fs::copy(&path, &target) {
            tracing::warn!("agent memory migrate {}: {error}", path.display());
        }
    }
}

/// 加载好的持久记忆。
pub(super) struct AgentMemory {
    pub root: PathBuf,
    pub prompt: String,
}

/// profile 写了 `memory` 时：建目录、读索引、拼提示词。目录建不了不阻断运行，写入时再报错。
pub(super) fn load(
    profile: &AgentProfile,
    storage_root: &Path,
    workspace: &Path,
) -> Option<AgentMemory> {
    let scope = profile.memory?;
    let root = memory_root(&profile.name, scope, storage_root, workspace);
    if scope == MemoryScope::User {
        // 旧版 NoCode 把用户级记忆多套了一层 `memories/`，首次使用时搬到新位置
        migrate_markdown(&legacy_user_memory_root(&profile.name, storage_root), &root);
    }
    if let Err(error) = std::fs::create_dir_all(&root) {
        tracing::warn!(
            "agent memory directory {} not created: {error}",
            root.display()
        );
    }
    // 不存在或读不了的 MEMORY.md 都按空索引
    let index =
        std::fs::read_to_string(root.join(memories::MEMORY_INDEX_FILE_NAME)).unwrap_or_default();
    let prompt = build_prompt(&index, &root, scope);
    Some(AgentMemory { root, prompt })
}

fn build_prompt(index_content: &str, root: &Path, scope: MemoryScope) -> String {
    let mut memory_root = root.to_string_lossy().into_owned();
    if !memory_root.ends_with(MAIN_SEPARATOR) {
        memory_root.push(MAIN_SEPARATOR);
    }
    let index = memories::format_memory_index_content(index_content);
    let prompt = PROMPT_TEMPLATE
        .replacen("<MEMORY_ROOT>/", &memory_root, 1)
        .replacen("<SCOPE_GUIDANCE>", scope_guidance(scope), 1);
    let index = if index.is_empty() {
        EMPTY_INDEX.to_string()
    } else {
        index
    };
    [prompt.as_str(), "", "## MEMORY.md", "", index.as_str()].join("\n")
}

impl AgentProfile {
    /// 写明了 `tools` 又要持久记忆时补上 Write / Edit（原 `withPersistentAgentMemoryTools`）。
    pub fn with_memory_tools(mut self) -> Self {
        if self.memory.is_none() {
            return self;
        }
        if let Some(tools) = self.allowed_tools.as_mut() {
            for tool in PERSISTENT_MEMORY_TOOLS {
                if !tools.iter().any(|name| name == tool) {
                    tools.push(tool.to_string());
                }
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, scope: Option<MemoryScope>, tools: Option<Vec<&str>>) -> AgentProfile {
        AgentProfile {
            name: name.into(),
            description: "d".into(),
            memory: scope,
            allowed_tools: tools.map(|list| list.into_iter().map(str::to_string).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn roots_stay_inside_their_scope_directory() {
        let storage = Path::new("/data/memories");
        let workspace = Path::new("/repo");
        assert_eq!(
            memory_root("code reviewer", MemoryScope::User, storage, workspace),
            PathBuf::from("/data/memories/agent-memory/code-reviewer")
        );
        assert_eq!(
            memory_root("../../etc", MemoryScope::Project, storage, workspace),
            PathBuf::from("/repo/.nocode/agent-memory/------etc")
        );
        assert_eq!(
            memory_root("plugin:agent", MemoryScope::Local, storage, workspace),
            PathBuf::from("/repo/.nocode/agent-memory-local/plugin-agent")
        );
        assert_eq!(memory_key(""), "unknown");
    }

    #[test]
    fn loading_creates_the_directory_and_reads_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let reviewer = profile("reviewer", Some(MemoryScope::Project), None);
        let memory = load(&reviewer, &dir.path().join("store"), dir.path()).unwrap();
        assert!(memory.root.is_dir());
        assert!(memory.prompt.starts_with(
            "# Persistent Agent Memory\n\nYou have a persistent, file-based memory system at `"
        ));
        assert!(memory.prompt.contains(&format!(
            "{}{MAIN_SEPARATOR}`. This directory already exists",
            memory.root.display()
        )));
        assert!(memory.prompt.contains(
            "- Since this memory is project-scope and shared with your team via version control"
        ));
        assert!(memory
            .prompt
            .ends_with(&format!("## MEMORY.md\n\n{EMPTY_INDEX}")));
        assert!(!memory.prompt.contains("<SCOPE_GUIDANCE>"));

        std::fs::write(
            memory.root.join("MEMORY.md"),
            "- [Style](style.md) — terse reviews\n",
        )
        .unwrap();
        let memory = load(&reviewer, &dir.path().join("store"), dir.path()).unwrap();
        assert!(
            memory
                .prompt
                .ends_with("## MEMORY.md\n\n- [Style](style.md) — terse reviews"),
            "{}",
            memory.prompt
        );
        assert!(load(&profile("plain", None, None), dir.path(), dir.path()).is_none());
    }

    #[test]
    fn explicit_tool_lists_gain_write_and_edit() {
        let listed =
            profile("a", Some(MemoryScope::User), Some(vec!["Read", "Edit"])).with_memory_tools();
        assert_eq!(listed.allowed_tools.unwrap(), vec!["Read", "Edit", "Write"]);
        let inherit = profile("b", Some(MemoryScope::User), None).with_memory_tools();
        assert_eq!(inherit.allowed_tools, None);
        let no_memory = profile("c", None, Some(vec!["Read"])).with_memory_tools();
        assert_eq!(no_memory.allowed_tools.unwrap(), vec!["Read"]);
    }
}
