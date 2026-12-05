// @ts-check
// 状态面板、子代理目录与转录、计划详情。
import { useEffect, useMemo, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query } from "../core/api.js";
import { rpc } from "../core/rpc.js";
import { activeWorkspace, serverInfo } from "../core/store.js";
import { StaticMarkdown } from "../chat/markdown.js";
import { SessionView, activeView, changedFiles } from "../chat/model.js";
import { Timeline } from "../chat/timeline.js";
import { panelModel, planEntries } from "../chat/statusModel.js";
import { TodoList, PlanBody } from "../chat/tools.js";
import { toolKind, unframedHandback } from "../chat/toolkind.js";
import { formatTokens } from "../composer/pickers.js";
import { openFile, openFileChanges, openSubagent, openSubagents } from "./links.js";
import { GoalSection, PlansSection } from "./statusPanel.js";
import { fsRevision } from "./watch.js";

/** @param {{title:string,children:any}} props */
function Section({ title, children }) {
  return html`<section class="status-section">
    <h3>${title}</h3>
    ${children}
  </section>`;
}

/** @param {{entry:any}} props */
function SubagentRow({ entry }) {
  const label = entry.description || entry.subagent_type;
  return html`<button class=${"subagent-row " + entry.status} onClick=${() => openSubagent(entry.call_id, label, entry.prompt || "")}>
    <span class="dot"></span>
    <span class="subagent-title">${label}</span>
    <span class="subagent-type">${entry.subagent_type}</span>
    <span class="subagent-state">${t(`subagent.${entry.status}`)}</span>
  </button>`;
}

/** 运行中的后台任务：一行一个，可以停止。 @param {{view:any,task:any}} props */
function BackgroundTaskRow({ view, task }) {
  const stop = () => rpc("task.stop", { session_id: view.id, task_id: task.task_id }).catch(() => {});
  return html`<div class="subagent-row running">
    <span class="dot"></span>
    <span class="subagent-title" title=${task.command || task.description}>${task.description || task.command || task.task_id}</span>
    <span class="subagent-type">${task.task_type === "local_bash" ? "Bash" : task.agent_type || "Agent"}</span>
    <button class="icon-btn" title=${t("status.stopBackgroundTask")} aria-label=${t("status.stopBackgroundTask")} onClick=${stop}>
      <${Icon} name="square" />
    </button>
  </div>`;
}

export function StatusPane() {
  const view = activeView.value;
  const workspace = activeWorkspace.value;
  const [git, setGit] = useState(/** @type {any} */ (null));
  useEffect(() => {
    let live = true;
    getJson(`/api/git/status?${query({ workspace })}`).then(
      (data) => live && setGit(data),
      () => live && setGit(null),
    );
    return () => {
      live = false;
    };
  }, [workspace, fsRevision.value]);
  const files = view ? changedFiles(view.items.value) : [];
  const todos = view?.todos.value || [];
  const subagents = view?.subagents.value || [];
  const running = subagents.filter((entry) => entry.status === "running");
  const background = (view?.tasks.value || []).filter((task) => task.status === "running" && (task.background || task.task_type === "local_bash"));
  const context = view?.context.value;
  // 目标和计划两节和浮动状态面板的是同一份（那边其余几节这里各有自己的写法）
  const panel = view
    ? panelModel({
        git: null,
        goal: view.goal.value,
        checks: view.goalChecks.value,
        goalTodos: view.goalTodos.value,
        todos: [],
        items: view.items.value,
        tasks: [],
        subagents: [],
        turnStartedAt: 0,
      })
    : null;
  return html`<div class="status-pane">
    <${Section} title=${t("status.environment")}>
      <dl class="status-kv">
        <dt>${t("status.workspace")}</dt><dd title=${workspace}>${workspace}</dd>
        ${git?.branch ? html`<dt>${t("status.branch")}</dt><dd>${git.branch}</dd>` : null}
        <dt>${t("status.model")}</dt><dd>${view?.model.value || serverInfo.value?.model || "-"}</dd>
        ${view ? html`<dt>${t("status.mode")}</dt><dd>${t(`mode.${view.mode.value}`)}</dd>` : null}
        ${context?.window
          ? html`<dt>${t("status.context")}</dt><dd>${formatTokens(context.tokens)} / ${formatTokens(context.window)}</dd>`
          : null}
      </dl>
    <//>
    ${panel && (panel.goal || panel.plans.length)
      ? html`<div class="sp sp-embedded">
          <div class="sp-content">
            ${panel.goal ? html`<${GoalSection} view=${view} model=${panel} separated=${false} />` : null}
            ${panel.plans.length ? html`<${PlansSection} plans=${panel.plans} separated=${!!panel.goal} />` : null}
          </div>
        </div>`
      : null}
    ${todos.length
      ? html`<${Section} title=${t("status.todos")}><${TodoList} todos=${todos} /><//>`
      : null}
    ${background.length
      ? html`<${Section} title=${t("status.backgroundTasks")}>${background.map((task) => html`<${BackgroundTaskRow} key=${task.task_id} view=${view} task=${task} />`)}<//>`
      : null}
    ${running.length
      ? html`<${Section} title=${t("status.subagents")}>${running.map((entry) => html`<${SubagentRow} key=${entry.call_id} entry=${entry} />`)}<//>`
      : null}
    <${Section} title=${t("status.changes")}>
      ${files.length
        ? html`<ul class="cs-list">
            ${files.map(
              (file) => html`<li key=${file.path}>
                <button onClick=${() => openFile(file.path)} title=${file.path}>
                  <span class="cs-name">${file.path.split("/").pop()}</span>
                  <span class="stats"><span class="add">+${file.added}</span> <span class="del">-${file.removed}</span></span>
                </button>
              </li>`,
            )}
          </ul>`
        : html`<div class="pane-hint">${git?.files?.length ? t("status.gitDirty", { count: git.files.length }) : t("status.noChanges")}</div>`}
      <button class="link-btn" onClick=${() => openFileChanges()}>${t("changes.review")}</button>
    <//>
    ${subagents.length ? html`<button class="link-btn" onClick=${() => openSubagents()}>${t("subagent.all")}</button>` : null}
  </div>`;
}

export function SubagentsPane() {
  const view = activeView.value;
  const list = view?.subagents.value || [];
  if (!list.length) return html`<div class="pane-hint">${t("subagent.none")}</div>`;
  const groups = ["running", "completed", "failed"]
    .map((status) => ({ status, rows: list.filter((entry) => entry.status === status) }))
    .filter((group) => group.rows.length);
  return html`<div class="status-pane">
    ${groups.map(
      (group) => html`<${Section} key=${group.status} title=${t(`subagent.${group.status}`)}>
        ${group.rows.map((entry) => html`<${SubagentRow} key=${entry.call_id} entry=${entry} />`)}
      <//>`,
    )}
  </div>`;
}

/** Agent 工具结果和后台回执里的 agentId。 @param {string|undefined} output */
function agentIdOf(output) {
  return /agentId: (agent_[A-Za-z0-9-]+)/.exec(output || "")?.[1];
}

/**
 * 子代理详情：转录用正常的时间线只读渲染（完整的工具卡片、思考、改动摘要），子代理在跑时每 2 秒重新拉一次。
 * 转录是独立的只读文件：服务端在父会话的运行目录里按 agentId 定位；还在跑的前台子代理结果里还没有 agentId，按工具调用 id 找。
 * 拉到之前（或找不到）先显示任务说明和结果。
 * @param {{tab:import("./links.js").PaneTab}} props
 */
export function SubagentPane({ tab }) {
  const view = activeView.value;
  const entry = view?.subagents.value.find((candidate) => candidate.call_id === tab.callId);
  const agentId = agentIdOf(entry?.output);
  const running = entry?.status === "running";
  const child = useMemo(() => new SessionView(`subagent:${tab.callId}`, { readOnly: true }), [tab.callId]);
  const [state, setState] = useState(/** @type {{loaded:boolean,error:string|null}} */ ({ loaded: false, error: null }));
  useEffect(() => {
    if (!view) return;
    let live = true;
    /** @type {ReturnType<typeof setTimeout>|undefined} */
    let timer;
    const run = agentId ? { agent_id: agentId } : { tool_use_id: tab.callId };
    const load = () => {
      getJson(`/api/subagents/transcript?${query({ session_id: view.id, ...run })}`)
        .then(
          (messages) => {
            if (!live) return;
            child.hydrate({ messages: Array.isArray(messages) ? messages : [], status: running ? "running" : "idle", workspace: view.workspace.peek() });
            // 在跑的一轮照常展开，结束后收进「已工作」
            child.turnRunning.value = running;
            setState({ loaded: true, error: null });
          },
          (failure) => live && setState((prev) => ({ loaded: prev.loaded, error: failure.message })),
        )
        .finally(() => {
          if (live && running) timer = setTimeout(load, 2000);
        });
    };
    load();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [view?.id, tab.callId, agentId, running]);
  if (state.loaded) {
    return html`<div class="subagent-pane"><${Timeline} view=${child} surface="subagent" /></div>`;
  }
  return html`<div class="subagent-pane">
    <div class="status-pane">
      ${tab.prompt ? html`<pre class="plan-raw">${tab.prompt}</pre>` : null}
      ${state.error ? html`<div class="pane-hint error">${state.error}</div>` : null}
      ${entry?.output
        ? html`<${StaticMarkdown} source=${unframedHandback(entry.output)} class="msg-assistant" />`
        : state.error
          ? null
          : html`<div class="pane-hint">${t("common.loading")}</div>`}
    </div>
  </div>`;
}

/** 计划详情：标签指定了第几个计划就显示它，否则显示待批准的或最新的计划。 @param {{tab:import("./links.js").PaneTab}} props */
export function PlanPane({ tab }) {
  const view = activeView.value;
  const items = view?.items.value || [];
  const chosen = tab.plan == null ? null : planEntries(items)[tab.plan];
  const planTool = [...items].reverse().find((item) => item.kind === "tool" && toolKind(item.name) === "plan");
  const pending = view?.asks.value.find((ask) => ask.kind === "plan");
  const plan = chosen?.markdown ?? pending?.plan ?? (planTool?.kind === "tool" ? planTool.input.value?.plan : undefined);
  if (!plan) return html`<div class="pane-hint">${t("plan.none")}</div>`;
  return html`<div class="status-pane"><${PlanBody} plan=${plan} /></div>`;
}
