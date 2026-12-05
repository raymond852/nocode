# NoCode — Rust coding agent

用 Rust 写的 coding agent 桌面应用（AI 编程工作台），从 [ZCode](../ZCode) 改写而来。只做桌面端：

- **砍掉远程登录**：没有 SSH / WSL / Docker 远程工作区，没有 OAuth 账号登录（Z.ai / BigModel 账号、
  Coding Plan、云端账号面板），没有手机远程控制、中继和 Android 端。模型只用 **API Key** 接入。
- **砍掉终端界面和命令行**：没有 TUI、REPL、`zcode run` / `serve` 等子命令，唯一的产物是桌面应用。
- **砍掉插件子系统**：没有插件市场、安装器和插件根目录；配置里的 `plugins` 键会被容忍并忽略。
  Skills 保留。

## 结构

```
crates/
├── nocode-protocol  # JSON-RPC 风格协议：方法、通知、载荷类型
├── nocode-providers # 模型客户端：Anthropic Messages / OpenAI Responses / OpenAI 兼容（SSE 流式、重试）
├── nocode-tools     # 模型工具：Bash / Read / Write / Edit / Glob / Grep / WebFetch / TodoWrite …
├── nocode-core      # Agent 运行时：turn 循环、会话 JSONL、权限闸门、系统提示词、压缩、回退与分叉、
│                     #   输入队列、记忆、skills、自定义命令、子 agent、MCP、定时任务
├── nocode-server    # Axum Router + 内嵌 Web UI（原生 JS，无构建步骤，include_dir）；可进程内或监听端口
└── nocode-desktop   # 包名 nocode：Tauri 2 桌面壳，窗口加载内嵌页面，RPC/终端/HTTP 全部走 IPC（不监听端口）
```

桌面壳只负责原生能力：应用菜单、系统通知、托盘与未读角标、关窗/退出确认、窗口尺寸与缩放记忆、
`nocode://` 链接与单实例、登录 shell 环境、Finder / 资源管理器右键打开、保持唤醒、运行日志。
界面和协议全部来自 `nocode-server`：桌面端经 `src/bridge.rs` 把 `/ws` 和 `/api/*` 桥到
Tauri invoke/event，页面与原生进程之间没有 TCP 连接。

调试时设 `NOCODE_DEBUG_PORT=<端口>` 可额外在回环地址监听同一个进程（终端会打印带 token 的地址），
方便用浏览器连同一份会话状态；正常启动不绑定任何端口。

## 构建与运行

```bash
cargo build --release -p nocode   # target/release/nocode
cargo test --workspace             # 全部单元与集成测试
cargo run -p nocode               # 开发运行（需要图形环境）
```

打包成 `.app` / 安装包用 Tauri CLI 2.x：在 `crates/nocode-desktop` 下执行 `cargo tauri build`。

## 模型配置（仅 API Key）

在设置 → 模型里配置，写入 `~/.nocode/config.toml`；也可以直接编辑这个文件。
设置页保存的 API Key 会以 AES-256-GCM 加密后放进 `~/.nocode/v2/credentials.json`（0600），
`config.toml` 里只留供应商配置，不再出现明文 Key；手写的 `api_key` 仍能读取。
`OPENAI_API_KEY`、`ZAI_API_KEY` 这类环境变量不会被读取。
内置供应商：Anthropic、OpenAI、Z.ai、BigModel、DeepSeek、本地 Ollama（无需 key），
另外可以加任意 OpenAI 兼容或 Anthropic 兼容的端点。

```toml
[default]
provider = "zai"
model = "glm-4.7"

[providers.zai]
api_key = "你的 key"          # 也可以只在设置页填

[providers.local]
kind = "openai-compatible"
base_url = "http://localhost:11434/v1"
model = "qwen3-coder"
```

## MCP 服务器

在设置 → MCP 服务器里管理。用户级写在 `~/.nocode/cli/config.json` 的
`mcp.servers` 里，项目级写在 `<项目>/.nocode/config.json` 里。如果某一级一个 server 都没声明，会列出同级
`.agents/mcp.json` 的 `mcpServers`，这些只能开关。

支持 stdio 和 HTTP，第三方 MCP 的 OAuth 授权保留。项目级的 server 要先在设置页点「信任」才会启动。

```json
{
  "mcp": {
    "servers": {
      "demo": { "type": "stdio", "command": "python3", "args": ["-m", "my_mcp_server"] }
    }
  }
}
```

`config.toml` 里旧写法的 `[mcp.servers.<名字>]` 仍然生效；和 JSON 里同名时，以 JSON 为准。

## 扩展：Skills、自定义命令、子 agent

Markdown 约定与原版一致，先到先得。Skills 和自定义命令按「用户目录 → 从当前目录向上到仓库根的
每一级项目目录（`.nocode` 优先于 `.agents`）」发现；子 agent 只看用户目录和工作区根的 `.nocode/agents/`：

| 类型 | 用户目录 | 项目目录 | 文件 |
| --- | --- | --- | --- |
| skill | `~/.nocode/skills/`、`~/.agents/skills/` | `.nocode/skills/`、`.agents/skills/` | `<名字>/SKILL.md` |
| 自定义命令 | `~/.nocode/commands/` | `.nocode/commands/`、`.agents/commands/` | `<名字>.md` |
| 子 agent | `~/.nocode/agents/` | `.nocode/agents/` | `<名字>.md`（同名覆盖内置的 `general-purpose`、`Explore`） |

子 agent 的模型覆盖与禁用列表读 `~/.nocode/v2/agents-state.json`（原版格式）。

在设置 → 技能里可以搜索、开关、删除技能，也能看扫描诊断。开关写在 `cli/config.json` 的 `skills` 里，下一轮生效。
内置的 `skill-creator` 每次启动都会重新写到 `~/.nocode/skills/.system/`，所以改了也会被覆盖，也不能删。
「新建」会开一个带 `$skill-creator` 的新任务。

记忆和原版一样默认关闭。设置 → 记忆里的「工作区记忆」开关存在 `v2/setting.json` 的 `memoryEnabled`，
新会话生效。打开后，agent 用 Write / Edit 维护 `cli/memories/projects/<slug>-<hash>/memory/` 里的 Markdown，
写这些文件不用确认；设置页列出这些文件，可以用编辑器打开。

## 从其他 Agent 导入技能和 MCP

在设置 → 技能或 MCP 服务器页右上角点「⋯ → 导入」，和原版的「从外部 Agent 导入」一样用。它会扫描
Claude Code、Codex、OpenCode、Qwen Code、Trae 等工具的全局目录；打开了工作区时，也扫描项目里的对应目录。
勾选要的条目，导入到全局或项目都行。

- 技能默认在 `~/.nocode/skills`（或 `<项目>/.nocode/skills`）里建一个软链，指向原目录；也可以选择「复制」。
  目标里已有同名目录或同名技能的会跳过，不会覆盖。
- MCP 条目写进对应级别的配置文件，`timeout` 和 `startup_timeout_sec` 会去掉；已有同名条目的跳过。

## 数据目录

默认 `~/.nocode/`。可用 `NOCODE_DATA_DIR` 整体指到别处；变量指向的就是数据目录本身，
不会再拼一层 `.nocode`。不读取原版 ZCode 的 `~/.zcode`，也没有旧数据迁移。

| 位置 | 内容 |
| --- | --- |
| `config.toml` | 供应商、模型等配置（0600） |
| `cli/config.json` | MCP 服务器、技能开关 |
| `skills/` | 用户技能，`.system/` 下是内置技能 |
| `v2/credentials.json` | 加密后的 API Key / MCP OAuth 凭据（0600） |
| `sessions/` | 会话记录（JSONL），子 agent 会话在 `sessions/subagents/` |
| `cli/memories/projects/<slug>-<hash>/memory/` | 项目记忆（与原版同构） |
| `agent-memory/<key>/` | 子 agent 用户级持久记忆 |
| `read-file-state/` | 每个会话读过哪些文件，重启后 Edit / Write 仍认得 |
| `logs/YYYY-MM-DD.log` | 桌面端运行日志，保留 14 天；级别用 `RUST_LOG` 或 `logging.level` 调 |
| `desktop.json`、`projects.json` | 窗口与项目列表 |
| `cli/db/db.sqlite` | 输入队列与项目权限规则 |
| `v2/tasks-index.sqlite` | 定时任务 |
| `v2/agents-state.json` | 内置子 agent 的模型覆盖、禁用列表 |
| `v2/setting.json` | 应用设置（工作区记忆开关等） |

定时任务库默认在 `<数据目录>/v2/tasks-index.sqlite`；`v2/setting.json` 的 `dataBaseDir`
如果显式设置了，就作为另一个数据根（同样直接拼 `v2/`）。

## 与原版的差异

- 原版插件、远程工作区、账号登录、手机端、TUI 与命令行都不移植（见开头）。
- 项目配置文件名改为 `nocode.json` 和 `.nocode/config.json`，不再读取原版的 `zcode.json` / `.zcode`。
- 原版的动态 workflow 没有移植。
- 还没对齐和还没完成的部分逐项列在 `docs/TODO.md`。
- `docs/parity/` 是 2026-11-02 移植开始时的差距分析快照，状态早已过时，仅供参考。

## 许可证

Apache License 2.0，见 [`LICENSE`](LICENSE)。本项目是 ZCode 的 Rust 桌面重写版，
来源说明与第三方许可见 [`NOTICE.md`](NOTICE.md)。
