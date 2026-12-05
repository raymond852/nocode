# 还没对齐和还没完成的

更新于 2026-11-16。这份清单是对照原版 ZCode（`~/git/ZCode`）逐项读当前代码得出的，没有逐条跑起来验证。
`docs/parity/` 里 11 月 2 日的旧快照只用作核对清单。按范围砍掉的部分（远程登录、TUI 与命令行、插件子系统）不算缺口，这里不列。
2026-11-08 删掉了一批移植了却没接线的代码，相关条目注明“已删”，原实现都在提交 9ab04d9 里。
2026-11-14 复核：改正了几处过时的说法（Gen UI、提交状态、小节引用），补记了原版没有的浏览器操作。
复核时 P0 的 11 条都还没做，当天做完，只剩文件树在 Windows、Linux 上的「打开方式」。
2026-11-16 P1 的 24 条做完了 22 条：Guarded 的 Windows 删除规则没做，设置-通用只剩 shell 选择没做，两处都依赖 Windows 上的 Bash 工具。
调研时有几条改了口径（Agent 嵌套、状态面板、设置-子代理的权限模式、检查点通知等），照原版改正在各条下面，和原版不一样的地方也写在各条下面。
P0 和 P1 里运行时、工具、子代理的几条（含权限卡片、设置-子代理）随 b779179 提交，其余还没提交。

路径写法：这边的路径相对仓库根。原版路径用前缀：

- `core/` = `ZCode/apps/zcode-cli/packages/core/src/`
- `adapters/` = `ZCode/apps/zcode-cli/packages/adapters/src/`
- `bootstrap/` = `ZCode/apps/zcode-cli/packages/bootstrap/src/`
- `ui/` = `ZCode/packages/ui/src/`
- `services/` = `ZCode/packages/services/src/`
- `desktop/` = `ZCode/packages/desktop/src/main/`

优先级 P0–P3 沿用 `docs/parity/` 的标注。

## 先看这几条

没有阻塞项（2026-11-06）。

以下 5 项已完成（2026-11-03）：

- ~~原版已有的数据读不到~~：数据根改为 `~/.nocode`，项目记忆、子代理记忆、`agents-state.json`、
  `cli/config.json` / `v2/provider_config.json` 都已接上。按 2026-11-06 的决定，不再读取原版 `~/.zcode`，
  也不提供旧数据迁移。
- ~~安全~~：WebFetch 增加 DNS 解析校验并钉住解析结果；plan 模式按 `destructiveHint` 拒绝破坏性 MCP 工具；
  `config.toml` 原子写 + 0600，API Key 移入加密的 `v2/credentials.json`。
- ~~配置项解析了却不生效~~：`features.subagent`、`features.memory`、`memory.use`、
  `toolConcurrency.maxConcurrency`、`modelStream.idleTimeoutMs`、`logging` 都已接线。
- ~~工具没有统一超时~~：Read/Write/Edit/Glob/Todo/Skill 30s、TaskStop/SendMessage 10s、
  WebSearch/WebFetch 60s、ReadSessionContext 300s；超时错误类型 `tool_timeout`。
  仍未做"排队等模型时暂停计时"（这边没有 provider 排队机制）。
- ~~推送~~：clean 且无上游的分支现在显示"发布分支"按钮，服务端自动 `--set-upstream`。
  2026-11-14 起远端照原版的顺序选（`branch.<分支>.remote` → `remote.pushDefault` → `origin` → 唯一的远端），不再写死 origin。

以下几项也已完成（2026-11-05），MCP、技能、记忆的行为和设置页对齐原版（项目配置文件名已改为 `nocode.json` / `.nocode`）：

- ~~MCP 设置页~~：stdio / HTTP、env、headers、超时、OAuth、协议版本、粘贴 JSON；用户级写 `cli/config.json` 的
  `mcp.servers`，项目级写 `<项目>/.nocode/config.json`，`.agents/mcp.json` 的条目只能开关。改写只动那一项，
  其余内容和键顺序原样保留。
- ~~技能设置页~~：和原版一样递归扫描全部根，有作用域、搜索、开关、删除、扫描诊断和详情。开关写
  `cli/config.json` 的 `skills`。内置 `skill-creator`（原版是默认启用的官方插件）启动时写到 `skills/.system/`。
- ~~从外部 Agent 导入~~：技能（16 个来源）和 MCP（12 个来源）都能从各家 Agent 的全局目录和项目目录导入。
  技能默认建软链，也可以复制；同名或同目录的跳过，不覆盖。`crates/nocode-core/src/agent_import.rs`。
- ~~记忆~~：去掉了原版没有的 `memory` 工具，改用 Write / Edit 加上 `memory.file.markdown` 免确认规则；
  「工作区记忆」开关（`v2/setting.json` 的 `memoryEnabled`，和原版一样默认关闭）和只读的记忆文件列表都有了。

以下几项也已完成（2026-11-06）：

- ~~ToolSearch / DeferredToolCall~~：实现 local 模式（`v2/setting.json` 的 `toolSearchMode`，默认 off；
  设置页「通用 → 工具搜索」可切 off/auto/local）。MCP 工具默认延迟加载，`alwaysLoad` 豁免；
  Explore 子代理能看到两个控制工具和完整目录，但请求里只出现已发现的定义。原生 `defer_loading` /
  `tool_reference` 模式仍未做。
- ~~模型设置~~：模型元数据、排序、供应商/模型启停、连通性测试，以及自定义供应商重命名
  （只改显示名 `label`，provider id 不变）。

## 范围决定（2026-11-06）

- **Windows 继续兼容**：Windows 专属缺口（guarded 删除规则、托盘）保留在清单里，不移出范围。
- **`config.toml` 接受整份重写**：注释和字段顺序丢失不再作为待办；要保住就换 `toml_edit`，暂不投入。
- **以下大块明确不做**：动态 workflow、Mailbox、MCP Apps/resources、自动更新、多窗口、资源管理窗口。
  清单里保留条目只为了对照原版，不再按缺口排期。

## 已按决定处理（2026-11-03）

- **许可证**：工作区改成 Apache-2.0，补了 `LICENSE`（与原版同一份）和 `NOTICE.md`
  （来源、第三方许可与 AI 执行风险说明）。
- **和原版不同名**：`productName` 改为 `NoCode`，链接协议改为 `nocode://`；菜单、托盘、
  窗口标题、关于框、Finder / 资源管理器右键、Web 标题与占位文案同步改名。
  bundle identifier 改为 `dev.nocode.rust`。
- **CLI/TUI**：工作区里只有 protocol / providers / tools / core / server / desktop 六个 crate，没有 CLI/TUI crate。
- ~~还没提交~~：上面“先看这几条”的修复和本次改名已随 9ab04d9 提交（2026-11-06）。

## 原版没有的

- **浏览器操作**（2026-11-14 时还没提交）：Agent 操控用户日常用的 Chrome，有 `BrowserNavigate`、`BrowserSnapshot`、
  `BrowserClick`、`BrowserType`、`BrowserScroll`、`BrowserScreenshot` 六个工具；用户在 agent 标签页上动手时自动暂停，
  状态面板可以暂停、继续。macOS 默认走 AppleScript + CGEvent 的原生路线，另有 Chrome 扩展经本机 gateway 连回来的备选路线；
  开关和路线在 `config.toml` 的 `[browser]`，设置页有「浏览器」一节（状态、配对 Token、下载扩展）。
  `crates/nocode-tools/src/browser/`、`crates/nocode-server/src/browser_gateway.rs`、`crates/nocode-server/browser-extension/`。
  和原版的内嵌浏览器（P3，见"右侧面板"）不是一回事，那个仍没做。

## 运行时与模型

对照 `docs/parity/runtime.md` 的 80 项：67 项已完成，5 项部分完成，6 项没做，2 项属于砍掉的范围。

### 部分完成

以下 6 项已完成（2026-11-14）：

- ~~单步最大输出~~（P0）：模型声明了上限就原样用，没声明或 ≤ 0 才用 32000。
  `crates/nocode-providers/src/catalog.rs` 的 `default_max_output_tokens`。
- ~~重试~~（P0）：`x-should-retry: false` 只让这边不看 Retry-After、照常退避；Retry-After 认 `retry-after-ms`、秒数和 HTTP 日期。
  `crates/nocode-providers/src/retry.rs` 的 `parse_retry_after`。
- ~~失败分类~~（P0）：照原版顺序分出 13 种 reason，`ProviderError::details()` 是唯一入口；沿错误链认出 TLS（`rustls::Error`，致命、
  不重试，压缩摘要也不再为它回退非流式）和代理错误（可重试），529 是可重试的 `provider_overloaded`。`TurnFailed` 带上 reason、status_code、
  retry_after_ms，错误行下面显示「HTTP 529 · 建议 41 秒后再试」这样的小字。`crates/nocode-providers/src/error.rs`，
  真 TLS 服务和假代理的集成测试在 `crates/nocode-providers/tests/transport_failures.rs`。
- ~~自动压缩~~（P0）：自动压缩最多试 3 次，手动和反应式各 1 次；模型错误和空摘要会重试，取消、超限耗尽、媒体超限、摘要里调工具不重试，
  熔断计数每次操作只加一。时间线上同一行就地显示「正在重试压缩上下文（2/3）」。和原版一样，历史里不到两组带回复的消息时跳过压缩。
  `crates/nocode-core/src/agent.rs` 的 `run_compaction`、`summarize_attempt`。
- ~~摘要请求的缓存~~（P0）：摘要请求照 skipCacheWrite 把缓存标记前移一条，重选或截断后重算；工具的 strict 标记和主请求一致。
- ~~超长时保留哪些消息~~（P0）：按一次回复分组（assistant 消息新加可选的 `reply_id`，旧会话按一条 assistant 一组）。
  auto 和 reactive 照原版把较新的组移进保留尾，手动压缩按缺口或 20% 截断。`crates/nocode-core/src/compact.rs`。

以下 3 项也已完成（P1）：

- ~~会话记录~~（P1）：已完成（2026-11-15）。每轮结束先写一条结局记录（`SessionRecord::Outcome`：completed、error、interrupted；
  出错时带错误码、reason、状态码、建议的等待时间和这一轮的用户消息 id），再广播状态。`/api/sessions` 的行带 `last_outcome`，
  侧栏里出错的任务有红点；转录把失败投影成 `{"type":"failed"}`，刷新后错误行还在。`crates/nocode-core/src/session.rs`。
- ~~分叉~~（P1）：选区旁路对话已完成（2026-11-16）。`session.side_chat` 建一个继承父会话上下文的辅助对话
  （`task_type = "selection_side_chat"`，继承的历史在界面上隐藏），它不进任务列表、搜索、未读和桌面通知；
  辅助对话里不能编辑重发、重试、分叉、回退，也不能用 `/goal`。`crates/nocode-core/src/session_fork.rs`；界面见"对话与输入"。
- ~~事件~~（P1）：已完成（2026-11-15）。
  - `session.title_updated`：自动标题写完、用户改名之后广播，侧栏和标题栏就地更新。
  - `model.changed`：照 `mode.changed` 广播给所有窗口。换模型的标记照原版按每轮第一条回复的模型比较，刷新后还在。
  - `tool.progress`：Bash 跑满 2 秒后每秒带上输出末尾 4096 字节，MCP 带进度和消息；hub 按调用只留最新一条。
  - 检查点创建通知不做：原版界面不消费它。这边检查点已经落盘（`SessionRecord::Checkpoint`），撤销按钮按这一轮的文件改动显示，加了也没人读。

  `crates/nocode-protocol/src/methods.rs`。

还没做完的：

- **后台任务通知**（P2）：通知不带分支代数，回退以后旧分支上任务的通知照样送达。
  `crates/nocode-tools/src/tasks.rs`、`crates/nocode-core/src/incoming.rs`；原版 `core/runtime/methods/background-notifications.ts`。

### 没做

- **边生成边执行只读工具**（P2）：同"工具"一节。
- **ToolSearch 的请求侧**（P2）：同"工具"一节的"ToolSearch 原生模式"。
- **输入预测**（P3）：原版 `core/runtime/methods/input-prediction-sidecar.ts`。
- **模型 IO 日志**（P3）：没有 model-io JSONL 和脱敏。原版 `adapters/model/runner-debug.ts`。
- **依赖 workflow 的重试预算**（P3）。
- ~~重试本轮~~（P1）：已完成（2026-11-15）。错误行上有「重试」，拿这一轮的原文走现成的 `turn.edit` 重发（原版也是走 `editUserQuery`），
  没加协议方法。失败可重试、有用户消息 id、当前空闲、不在辅助对话里时才显示。
  和原版的出入：原版只对一类网络错误显示，这边对所有可重试的失败都显示。`web/chat/timeline.js` 的 `ErrorRow`。
- **Microcompact**（P2）：清理旧工具结果，原版默认关闭。移植的那份没有配置能打开，已删。
  原版 `core/runtime/methods/microcompact.ts`。

### 其他不一致

- **没有个人模型规则**：原版能在设置里改某个模型的 contextWindow、maxOutput、inputFormat，这边 `ProviderEntry` 只有模型名列表。
  原版 `ZCode/packages/provider/src/facades.ts`。
- **失败事件缺 `source` 字段**：`TurnFailed`。
- **剥离思考块不留占位**：只剩思考内容的 assistant 消息直接丢掉；原版用 "[Thinking removed]"、"(no content)" 占位，并合并相邻消息。
  `crates/nocode-core/src/request_messages.rs`；原版 `adapters/model/reasoning-history-normalization.ts`。
- **流已打开、还没收到内容时失败**：这边一律走断流恢复，界面显示恢复中并占用恢复次数；原版在这一段用普通重试。
- **模型配置的保存方式**：API Key 已改为加密存储（`v2/credentials.json`，0600），`config.toml` 原子写且 0600；
  但每次保存仍整份重写，注释和字段顺序会丢。`crates/nocode-server/src/settings.rs`。
- **思考强度不保存**：只在内存里，重启应用后回到模型默认。

## 工具

对照 `docs/parity/tools.md` 的 67 项：49 项已完成，3 项部分完成，4 项没做，11 项属于砍掉的范围。

### 部分完成

- ~~工具入参校验~~（P0）：已完成（2026-11-14）。顶层是 JSON 字符串时再解析一次；按原版的 JSON Schema 子集查枚举、范围、
  嵌套必填，套上 `default`。原版 `.strict()` 的工具报 "An unexpected parameter `x` was provided"，ExitPlanMode 和 MCP 工具按 schema 的
  `additionalProperties` 判断，其余工具静默去掉多余的参数；报错文字照原版。SendMessage、Cron 改用共享的校验器。
  `crates/nocode-core/src/tool_input.rs`，工具的严格度是 `Tool::unknown_keys()`。
- ~~并行调度~~（P1）：已完成（2026-11-15）。先看 `destructive`，破坏性的一律串行，再看 `concurrency_safe`。
  `crates/nocode-core/src/tool_batch.rs`；原版 `core/tool/scheduler.ts`。
- ~~Agent 工具~~（P1）：已完成（2026-11-15）。同一轮的多个 Agent 可以并行；结果超过 120000 字节时写成 persisted-output，信封和别的工具一样。
  嵌套照旧不允许：原版的子运行时也关了子代理（`subagents.enabled: false`），这条原来写的「原版允许」不对。
  并行以后几个子代理可能同时弹权限卡片，卡片上没有来源标签。`crates/nocode-core/src/subagent/`；原版 `core/tool/handlers/agent.ts`。
- ~~MCP 工具~~（P1）：已完成（2026-11-15）。超过 200 KiB 的 base64 图片写进 artifact（按 mime 定扩展名），替换文字照原版；
  进度通知在工具卡片上显示进度条和消息（原版 `ToolCallProgressIndicator.tsx`）。`crates/nocode-core/src/mcp/result.rs`；原版 `core/mcp/index.ts`。
- ~~Bash 规则建议~~（P1）：已完成（2026-11-15）。移植了原版的 Fig 命令表：`scripts/convert-bash-command-registry.py` 从原版生成的
  `bash-command-registry.ts` 转出裁剪后的 JSON，编进二进制，来源和许可见 `NOTICE.md`。规则会跳过已知选项、按命令表找子命令，
  比如 `git -C x push` 建议成 `git push:*`；只读的调用不进规则。
  `crates/nocode-core/src/permission/bash_policy.rs`、`bash_registry.rs`；原版 `core/tool/handlers/bash-command-permission-policy.ts`。
- **Guarded 模式**（P1，这轮跳过）：缺 Windows 的三条删除规则（`cmd-delete-files`、`cmd-remove-tree`、`robocopy-delete`），只影响 Windows。
  依赖 Windows 上的 Bash 工具：现在 Bash 工具只认 POSIX shell，要先能用 cmd / Git Bash 跑。

### 没做

- ~~ToolSearch、DeferredToolCall~~：local 模式已实现（2026-11-06）。MCP 工具默认延迟加载，`alwaysLoad` 豁免；
  ToolSearch 负责搜索/展开定义，DeferredToolCall 在调度前改写成目标工具。Explore 现在能通过它们用上 MCP 工具。
- **边生成边执行工具**（P2）：现在要等模型整段输出结束才开始执行。原版 `core/runtime/methods/streaming-tool-coordinator.ts`。
- **ToolSearch 原生模式**（P2）：没有 `defer_loading`、`tool_reference`，请求也不带对应的 beta 头；目前只做 local 模式。
- **MCP app 工具**（P2）：没有 `app__<server>__<tool>`。原版 `core/mcp/app-tools.ts`。
- **Read 读视频和媒体 PDF**：没做。

### 其他不一致

- **两套 Bash 解析器**：只读分类用 `crates/nocode-tools/src/bash/parser.rs`，规则策略和 guarded 用
  `crates/nocode-core/src/permission/bash_parse.rs`，同一条命令两边可能切得不一样。
- **回退不回滚"读过的文件"**：`read-file-state/` 只在删除会话时清理。回退到某次 Read 之前，Edit、Write 仍然认为文件读过；
  原版在回退和恢复时会从剩下的消息重建。
- **ToolSearch 的已发现集合只在内存**：按会话保存在 `SessionState`，重启或恢复会话后要重新搜索；
  原版从历史里的 `tool_reference` 重建，压缩边界还会保留已发现清单。

## 扩展：子代理、MCP、记忆、斜杠命令、定时任务

对照 `docs/parity/extensions.md` 的 61 项：34 项已完成，5 项部分完成，6 项没做，16 项属于砍掉的范围。
它附带的磁盘格式清单里，项目配置、MCP 条目、信任库、skills 和自定义命令、定时任务库都兼容，
不兼容的列在下面。

### 子代理

- ~~配置不全生效~~（P1）：已完成（2026-11-15）。
  - `permissionMode` 照原版映射：bypassPermissions、dontAsk 到 yolo（父会话是 guarded 时仍是 guarded），acceptEdits 到 edit，auto、plan 照名字。
    声明了模式的子代理用自己的闸门判定，要问用户时转给父会话；没声明的跟着父会话的模式走。项目来源的 profile 不认这个字段。
    原来写的「内置 Explore 默认 yolo」不对：原版的内置 profile 不声明模式。
  - `skills` 过滤子代理能看到的技能目录和清单，加载名单外的技能报 "Skill is not allowed for subagent"。
  - `model`：本地 provider 名解析不到时，按目录模板 id 找已配置的 provider，旧的 `builtin:*` 走迁移表；`account:*` 解析不了。
    解析失败照原版报错，不悄悄退回父会话的模型。
  - 子会话写上 `parent_id` 和 `task_type = "subagent_child"`，Agent 工具的结果带 `child_session_id`（子代理视图按它找转录）。

  `crates/nocode-core/src/subagent/`；原版 `core/runtime/methods/subagent.ts`。
- **没移植**：自动转后台、丢弃过期分支的回复。

### MCP

- **elicitation、进度、日志没做**（P2）：初始化不声明 elicitation，`elicitation/create` 回 -32601；进度只用来续超时，
  日志只写 debug 日志；`list_changed` 只把工具标成过期，新建会话时才重拉。移植了却没接线的 elicitation 处理和
  Progress、Log、ToolsChanged 事件订阅已删。`crates/nocode-core/src/mcp/client.rs`；原版 `core/runtime/methods/mcp.ts`。
- **MCP Apps 和 resources**（P3，已按决定砍掉）：没有 `ui://` 应用，也没有 resources 订阅。
- 只读和破坏性标记、app 工具见"工具"一节。

### 记忆与配置

- **存储根不一致**：`storage.dir` 和 `NOCODE_STORAGE_DIR` 只有信任库和权限库认；MCP 信任库路径不展开 `~/`。
- **关会话不等记忆抽取**：直接取消在跑的抽取。移植过来的 60 秒等待（`EXTRACTION_DRAIN_TIMEOUT_MS`）没接线，已删。
  `crates/nocode-core/src/memory_extraction.rs`。

### 斜杠命令

- **`/goal`、`/rewind`、`/fork` 不在帮助里**：命令能用，但 `/help` 和 `/` 面板都不列（原版都列）。
  没有打开会话时，`/rewind` 会被当成普通消息发给模型。`crates/nocode-core/src/slash.rs`；原版 `ZCode/packages/shared/src/zcode-slash-command-help.ts`。
- **自定义命令的 `allowed-tools`、`model` 不生效**：认这两个 frontmatter 键（不报未知），但不限制工具、不换模型。
  `crates/nocode-core/src/commands.rs`。

### 定时任务

- 没移植或和原版有出入：错峰运行、标题冻结、未读、`presentation.cronAutomationId`、跳过的运行的清理、迁移 0003、`storage.dir`、
  "下次运行严格晚于当前"、校验错误的 JSON 格式。
- 设置页没有任务模板（P2）。原版的模板从远程目录拉取。
- 绑项目的任务（带 `projectId`）一律报 `project.creation-unavailable`：原版由 host 把项目解析成执行目录，
  这边没有项目；没接线的解析接口已删。`crates/nocode-core/src/automation/service.rs`。

### 没移植的大块

- **动态 workflow**（P2、P3，已按决定砍掉）：一期、二期都没做，`workflow`、`dwf`、`expert` 只是保留的命令名；旧版 Workflow 工具和 `/expert`（P3）也没有。
- **Mailbox**（P3，已按决定砍掉）：没有 `ZCODE_MESSAGE_ENABLED`，也没有 `<session-message>` 注入。原版 `adapters/mailbox/index.ts`。

## 界面

对照 `docs/parity/web-desktop.md` 的 77 项（含桌面壳）：39 项已完成，16 项部分完成，20 项没做，2 项属于砍掉的范围（IM 机器人、插件商店）。
前端代码在 `crates/nocode-server/web/src/`，下面简写成 `web/`。

### 对话与输入

- ~~提问卡片~~（P1）：已完成（2026-11-16）。键位照原版分卡片、选项、「其他」输入框三层（方向键、Tab、Space、Enter、Esc，输入法组字时不处理）；
  单选选中后自动下一题；「其他」是常显的多行输入框；允许空答案；可以翻页。数字键原版也不绑定，没加。
  倒计时在服务端：只给队首的问题计时，5 分钟没人回答就按空答案继续，界面只在最后一分钟显示倒计时；用户一操作就永久停表（`question.snooze`）。
  设置「通用 → 提问自动继续」默认开。
  和原版的出入：侧栏任务行没有倒计时圆环（原版 `TaskInteractionBadge`），卡片没有移动端折叠和来源标签；保留了选项预览（原版没有）；
  `timeout_ms` 只留给测试用，界面不显示。`web/chat/asks.js`、`crates/nocode-core/src/proto/gate.rs`；原版 `ui/ElicitationDialog.tsx`。
- ~~权限卡片~~（P1）：已完成（2026-11-15）。`PermissionRequest` 加了可选的 `rule_prefixes`；Bash 的「本项目」选项改叫「始终允许此命令」，
  下面用等宽字逐行列出会记住的前缀。`web/chat/asks.js`；原版 `ui/PermissionDialog.tsx`。
- **Write 覆盖已有文件**：执行前的权限卡把全文显示成新增，执行后的卡片才是真实 diff。
- ~~提及 chip~~（P1）：已完成（2026-11-16）。输入框换成 Lexical 0.42（只用不依赖 React 的包，放在 `web/vendor/lexical/`），
  文件、目录、技能、会话、子代理、命令都是能整体删除的 chip，编辑重发的输入框也换了；文件写成原版的 `[name](./path)`，目录以 `/` 结尾。
  和原版的出入：
  - 只从链接写法还原 chip，而且目标要以 `./`、`../`、`/` 开头（原版任何链接都当文件）；子代理和命令的 chip 刷新后回到纯文本。
  - 原版没有的：粘贴也还原 chip，方向键整体跳过 chip，光标落进 chip 会弹到边上。
  - 路径带空白或括号时写成 `<…>`；气泡里改版前的 `@路径` 显示成文件 chip；命令 chip 一律用终端图标（原版 compact、goal 各有图标）。

  `web/composer/`；原版 `ui/LexicalChatInput.tsx`。
- **编辑重发**：附件只能原样保留，不能增删。
- ~~时间线~~（P1）：已完成（2026-11-16）。按轮切成单元虚拟化，正在跑的一轮不进虚拟列表；离底 48 px 内算跟随，
  只有用户的滚轮、触摸、按键、拖滚动条能取消跟随。分叉分隔线「从对话中派生」，点了打开父会话，位置按转录里的 fork 标记定
  （fork 时消息 id 会重映射）；换模型的标记刷新后还在。历史条目的 key 按消息序号定，重新加载不再让行重新挂载。
  `web/chat/units.js`、`web/core/virtual.js`；原版 `ui/v4/ConversationTimeline.tsx`。
- ~~任务内查找~~（P1）：已完成（2026-11-16）。在单元数据上搜用户输入和助手文字，能跳到没渲染的行和折叠的工作组；
  「文件变更」范围展开并居中到匹配的文件。和原版的出入：高亮在查找栏开着时一直保留（原版 3 秒后淡出）；搜的是渲染后的 markdown 文字；
  文件变更范围最多 200 个文件、4000 行 diff。`web/chat/find.js`；原版 `ui/quickpick/TaskFindDialog.tsx`。
- ~~命令面板~~（P1）：已完成（2026-11-16）。按工作区记搜索历史（最多 20 条，选中结果时才记，可清空）；`>`、`#`、`@` 前缀切换范围；
  「最近变更」按最后一轮、改动次数排序，选中打开预览。原版「最近变更」的数据源写死为 null，界面上永远是空的，这边的是超出原版的。
  对话搜索仍只按标题匹配（原版走全文搜索）。`web/panes/palette.js`；原版 `ui/command-center/`。
- ~~目标~~（P2）：这条过时了。`goal.verification` 一直显示在状态面板的目标区块里，也能暂停、继续（9ab04d9 起）；
  原版的 `ConversationGoalBanner` 没有被用到。`web/panes/statusPanel.js`。
- **后台任务**（P2）：能列出和停止，缺输出查看、已结束列表、TaskOutput 和 TaskStop 的卡片。原版 `ui/v4/ConversationBackgroundWorks.tsx`。
- **子代理**：任务通知在对话里没有卡片；Agent 卡片只给图标和名字上色，没有头像。消息里的 `@子代理` 打开文件预览的问题随提及 chip 修好了。
- **工具卡片归类**：TodoRead、TaskOutput、TaskStop、ReadSessionContext、SendMessage 都落到通用卡片。`web/chat/toolkind.js`。
- **Gen UI**（P3）：内置 `visualize` 技能写的 `::visualize{...}` 视图已在对话里用沙箱 iframe 内联渲染；缺"复制图片"。
  MCP ext-apps 页面属于已砍掉的 MCP Apps。`web/chat/genui.js`、`crates/nocode-core/src/gen_ui/`。
- **选区旁路对话**：选区操作和辅助对话已完成（2026-11-16），只剩 `/side`、`/btw`（P2）。侧栏新标签页「辅助对话」；选中文字后的浮层里有
  「添加到当前任务」「在辅助对话中提问」；选区按原版的 `# userselect:` 块附在发送内容里（最多 8 段、每段 8000 字、共 16000 字）。
  和原版的出入：选区不能附批注；不能引用预览里的选区；隐藏的辅助对话标签不保活；创建失败时弹提示（原版只记日志）；编辑框里的选区只读。
  `web/chat/selection.js`、`web/composer/selections.js`。
- **没做**（P2）：数学公式和 Mermaid、轮次导航、分屏对话。

### 右侧面板

- ~~侧栏标签~~（P0）：标签总览已完成（2026-11-14）：搜索已开的标签（打分照原版），重开最近关闭的
  （每个工作区最多 8 条，和原版一样只在内存里）。`web/panes/sidepane.js`、`web/panes/links.js`。
- ~~Git 审阅~~（P0）：「分支」来源已完成（2026-11-14），改动由服务端 `/api/git/compare` 列出；行已虚拟化（`web/core/virtual.js`），
  diff 按来源和路径缓存，展开时才拉。口径和原版有意不同：这边比的是和默认分支的分叉点到工作区，已提交、未提交、未跟踪的都列，
  没有上游也能用；原版只列「上游...HEAD」的已提交改动（`services/git/gitService.ts`）。
- ~~提交与推送~~（P0）：推送对话框已完成（2026-11-14）：分支、远端分支、领先和落后数；推送失败时显示错误详情，可以复制；
  「提交并推送」时提交成功、推送失败，也在对话框里显示错误。推送超时从 180 秒放到 10 分钟。
- ~~分支切换~~（P1）：已完成（2026-11-16）。服务端用 `git switch --no-guess`，先查已在该分支、有冲突、有进行中的操作和名字是否合法，
  被未提交的改动挡住时返回问题种类和文件。界面照原版两步走（受影响的文件 → 提交），留空时用 `chore: checkpoint before switching to <分支>`，
  提交后自动重试切换；当前分支行显示未提交文件数；去掉了切换前的「仍要切换」确认。
  `crates/nocode-server/src/git.rs`、`web/panes/git.js`；原版 `ui/GitBranchSwitcher.tsx`。
- **文件树**（P0，只剩 Windows、Linux 的部分）：粘性目录、在 Finder 中打开、打开方式、从预览定位已完成（2026-11-14）。
  - Windows、Linux 的「打开方式」只列这边认得的编辑器，再加系统默认应用（`explorer`、`xdg-open`），不像原版那样按文件关联
    列出能打开它的程序（原版 `desktop/file-open-apps/windows.ts`、`linux.ts`）。
  - Linux 上「在文件管理器中打开」会报错：`revealInFileManager` 只认 Finder 和资源管理器。
  - 和原版的小出入：「在文件树中显示」放在预览头部（原版在 Git 改动卡片的菜单里）；「更多打开方式」弹出第二个菜单，不是子菜单；
    列出的应用里没有默认应用时就加一项「使用默认应用打开」（原版只在一个应用都没有时加）。

  `web/panes/files.js`、`crates/nocode-server/src/editors.rs`。
- ~~文件搜索与监听~~（P1）：已完成（2026-11-16）。用 `notify` 监听工作区，事件过忽略规则，150 ms 防抖、最长 1 秒，广播 `workspace.changed`，
  文件树、Git 面板、预览跟着刷新。缓存按签名作废，最多缓存 4 个工作区；遍历上限改成 20 万项；内置忽略表照原版补全。和原版的出入：
  - Git 面板和文件树同一个节奏刷新（原版等 60 秒）。
  - 每个工作区一个递归监听（原版按展开的目录）；一个连接同时只看一个工作区，因为桌面端刷新页面后还是同一个连接。
  - 事件只按根目录的 `.gitignore`、`info/exclude` 和全局 excludes 过滤，已跟踪但被忽略的文件改了不触发；`workspace.changed` 不带 `path`。
  - Linux 上照原版不递归，嵌套目录的改动靠工具结束后的刷新；内置忽略表里的目录在文件树里也不显示。

  `crates/nocode-server/src/workspace_watch.rs`、`workspace_fs.rs`；原版 `services/fileWatcher/`。
- ~~在编辑器中打开~~（P1）：已完成（2026-11-16）。文件夹的「打开方式」列出编辑器，记住选择；预览头部有分体按钮
  （「在 {application} 中打开」或「使用默认应用打开」，下拉列出能打开它的应用）；对话里和工具卡片上的文件链接有右键菜单
  （打开、前三个应用、更多打开方式、复制绝对路径、复制相对路径）。和原版的出入：文件夹的选择也记住（原版只记对话链接的）；
  对话链接按末尾的 `/` 判断是不是目录（原版先查文件）；服务端拒绝的路径没有应用选项，也不能在 Finder 中显示；
  没有「另存为」（属于 P3 的保存对话框）；工具卡片的菜单挂在「在右侧打开」链接上。`web/panes/editors.js`。
- ~~状态面板~~（P1）：已完成（2026-11-16）。侧栏「状态」标签复用浮动状态面板的目标和计划两块。这条原来说缺这两块，
  其实浮动面板一直有，只是侧栏标签没有。`web/panes/status.js`；原版 `ui/v4/ConversationStatusPanel.tsx`。
- ~~子代理视图~~（P1）：已完成（2026-11-16）。转录按父会话和 child id 取：child id 要是单段路径，用 `cli/agents/<父会话>/<agentId>/metadata.json`
  核对父会话；旧会话的工具结果里没有 child id 时按 metadata 的 `parentToolUseId` 找，不再全局按 prompt 匹配。侧栏标签用正常的时间线只读渲染完整卡片，
  子代理在跑时每 2 秒重新拉一次。和原版的出入：每次整份拉取；只读视图里不挂 Gen UI。
  `crates/nocode-server/src/sessions.rs`；原版 `ui/app-shell/SubagentSessionSidePane.tsx`。
- **同一个文件开出两个预览标签**：文件树按相对路径打开、工具卡片按绝对路径打开，标签认不出是同一个文件。以前就这样，这次顺手发现的。
- **没做**：Git 图（P2）、行评论（P2）、Office/PDF/媒体预览（P3）、Treemap 与白板（P3）、模型轨迹与开发者工具（P3）、
  内嵌浏览器（P3）、Computer use（P3）。

### 侧栏与任务

- ~~标题栏与任务菜单~~（P1）：已完成（2026-11-16）。标题栏文件夹按钮的浮层显示工作区名和路径、「最近活动」（每 60 秒刷新）、当前分支；
  任务菜单照原版顺序补了重启任务（`session.restart`）、在文件管理器中显示、复制路径、复制任务路径、复制日志路径。
  和原版的出入：任务路径是真实的 `sessions/<id>.jsonl`（原版是合成的 `.zcode-session` 路径）；日志路径是当天的日志文件，文件还没有也照给；
  重启最多等 10 秒让这一轮停下，等不到就报失败；没有 `/reload`、反馈、轨迹几项；分支只在打开浮层时取；对话工作区没有文件夹按钮。
  `web/sidebar/sidebar.js`、`web/main.js`；原版 `ui/TaskActionMenuContent.tsx`。
- **删除任务留下文件**：`sessions/<id>.title.json` 和 `cli/agents/<id>/` 不跟着删。以前就这样，这次顺手发现的。
  `crates/nocode-server/src/sessions.rs` 的 `session_delete`。
- **没做**（P2）：侧栏视图与分组；项目管理（多根、信任确认、软删除）；归档管理（分组、筛选、批量、自动归档）。

### 设置

- **缺的分区**：快捷键、工作区文件搜索、用量统计、项目（对照原版 `ui/settings/settingsPageConfig.ts`）。
  用量其实已在本地记录（`crates/nocode-core/src/usage_store.rs`），缺接口和页面；没接线的查询那层已删。
- **通用**（P1）：终端字体、「继承系统终端 Profile」、数据存储路径已完成（2026-11-16），只剩 shell 选择。
  - shell 选择这轮跳过：依赖 Windows 上的 Bash 工具（现在 Bash 工具只认 POSIX shell）。
  - 终端按自定义字体 → 检测到的系统终端 Profile → 默认字体栈的顺序取，新开的终端生效。检测器照原版移植：Windows Terminal、VS Code、
    iTerm2、Terminal.app、kitty、alacritty。和原版的出入：不继承字号，背景、前景、光标色用应用自己的；plist 直接解析，Terminal.app 的
    Profile 在 `Window Settings` 下按名字找，字体和颜色按 NSKeyedArchiver 解出来；iTerm2 的默认 Profile 按 "Yes" 或 Guid 认；
    mac 的字体名同时给出族名和 PostScript 名（Chromium 只认这两种，量过）；不是合法 CSS 标识符的名字加引号；alacritty.yml 只认一个子集。
    开关的说明文字照抄原版，提到了登录 shell 的环境变量，实际和原版一样只管字体和颜色。
  - 数据存储路径：选文件夹（桌面端用系统对话框，浏览器里手填）→ 保存：把当前数据根复制到 `<新路径>/.nocode`（不覆盖已有文件，
    跳过 `setting.json*` 和符号链接，旧数据留着），再把 `dataBaseDir` 写进 `~/.nocode/v2/setting.json`，重启后生效。
    和原版的出入：整个数据根都复制（原版只复制 `.zcode/v2`）；设了 `NOCODE_DATA_DIR` 时不能改；「重启后生效」的提示一直显示到重启；
    定时任务库跟着数据目录走；不检查 Windows 安装目录。

  `web/settings/general.js`、`crates/nocode-server/src/terminal_profile.rs`、`data_dir.rs`。
- ~~模型~~：模型元数据、排序、供应商重命名、启用和可用状态已完成（2026-11-06）。
- ~~子代理~~（P1）：已完成（2026-11-15）。保存时只改表单里的字段，其余 frontmatter 原样保留（原来会删掉 model、color 等十来个字段）；
  加了模型和推理强度（自定义的写 frontmatter，内置的写 `agents-state.json`）、颜色（8 种，新建默认黄色，Agent 工具卡片按它上色）、
  启用开关（只有用户级的有，改名时 id 跟着迁移）；名字照原版 3–50 个 `[A-Za-z0-9-]`。
  权限模式、最大轮数原版表单也不编辑，这边只保证保存不丢（`maxTurns` 原版运行时也不读）。
  和原版的出入：tools 仍是文本框；没加 injectAgentsMd 开关，只保留这个键；文案用「子代理」，不用原版的「子智能体」。
  `crates/nocode-server/src/personalization.rs`；原版 `ui/settings/SubagentsSection.tsx`。
- **外观、搜索范围**（P2）：缺代码预览、忽略规则编辑。
- **引导**（P2）：有欢迎页和配置卡，缺引导导入对话框（设置页里的「从外部 Agent 导入」已经有了）。
  原版 `ui/onboarding/OnboardingDialog.tsx`。
- **没做**（P2）：快捷键录制。
- 模型、归档这两页还是 `web/settings/legacy.js` 里的命令式 DOM。

## 桌面壳

- **菜单**（P2）：缺检查更新、清除数据、自定义快捷键、Windows 和 Linux 的主题化窗口按钮。`crates/nocode-desktop/src/menu.rs`；原版 `desktop/desktopApplicationMenu.ts`。
- **托盘与 Dock**（P2）：托盘只在 Windows 上创建，其他平台用角标；缺 Linux 托盘和 macOS 的 Dock 菜单。`crates/nocode-desktop/src/tray.rs`。
- **多窗口**（P2，已按决定砍掉）：每个工作区一个窗口没做，只有一个主窗口。原版 `desktop/desktopWindowLifecycle.ts`。
- **自动更新**（P2，已按决定砍掉）：没有。原版 `desktop/autoUpdater.ts`。
- **桌面工具**（P3）：有防休眠和日志，缺日志导出、保存对话框、PDF 导出、清除数据。原版 `desktop/exportLogs.ts`。
- **没做**（P3）：资源管理窗口（`desktop/resourceManagerWindow.ts`，已按决定砍掉）、按职业选择的界面模式（`ui/onboarding/OccupationOnboarding.tsx`）。

## 没验证过

- Windows 完全没测。
- 打包出的 `.app` 没启动过：平时检查桌面端是用 `target/debug/nocode` 套一个临时 `.app` 外壳跑的。
- WebSearch 的 beta header 没对真实服务验证。
- 第三方 MCP 的 OAuth 只对本机的假服务测过。
- 外部 Agent 导入：真实目录只扫过本机的 Claude Code、Codex，其余来源只在单元测试的假目录上验证过。
- 子代理面板同时列多个代理的情况：模拟模型每次给的调用 id 都一样，测不出来。
- 文件树的「打开方式」「在 Finder 中打开」和预览头部的同名按钮：只核对过菜单内容和接口返回，没真的点过（检查时不在本机启动应用）。
- 推送对话框的「复制」：内置浏览器不给剪贴板权限，只看到了复制失败的提示。
- P1 的界面改动只在内置浏览器（Chromium）里测过，没在桌面端的 WKWebView 里跑过，包括 Lexical 输入框、虚拟化的时间线和查找高亮。
- 终端继承系统 Profile：Terminal.app 的偏好只用构造的归档测过，iTerm2 用的是生成的 plist；mac 字体名的匹配只在 Chromium 里量过。
- 数据存储路径：桌面端「选择文件夹」的系统对话框没真的点过；迁移只在临时 HOME 下试过。
