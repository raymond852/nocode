// @ts-check
// 对话区右上角的浮动状态面板（对齐原版 summary panel）：Git 工具、目标、计划、进程、终端、子代理。
// 对话区够宽（≥1280px）时自动展开并把对话列往左让出位置，窄了收成一颗胶囊；也可以手动展开或收起。
import { signal } from "@preact/signals";
import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { getJson, query } from "../core/api.js";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { Floating, closeModal, openMenu, openModal, toast } from "../core/ui.js";
import {
  compactTodos,
  foldLabelKey,
  formatDuration,
  formatRunning,
  gitPrimaryAction,
  goalElapsed,
  goalIterations,
  goalRunning,
  longestRunning,
  panelModel,
  pickCapsule,
  todoCounts,
} from "../chat/statusModel.js";
import { BranchList, CommitBox, openPushDialog } from "./git.js";
import { openFileChanges, openPlan, openSubagent, openSubagents } from "./links.js";
import { fsRevision } from "./watch.js";

/** 对话区至少这么宽时自动展开，并把对话列左移。 */
const WIDE = 1280;
/** 折叠行的悬停预览：进入后多久打开、离开后多久关上（毫秒）。 */
const HOVER_OPEN_MS = 120;
const HOVER_CLOSE_MS = 80;

/** 用户选的显示方式：null = 自动，"panel" = 展开，"mini" = 胶囊。不落盘，切换会话时沿用。 */
const panelOverride = signal(/** @type {"panel"|"mini"|null} */ (null));
/** 面板占着对话区右侧：对话列和输入框要左移让位。 */
export const panelShift = signal(false);

/** @typedef {ReturnType<typeof panelModel>} PanelModel */

/** 每秒走一次的时钟，`active` 为假时停。 @param {boolean} active */
function useNow(active) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [active]);
  return now;
}

/** 工作区的 Git 状态：工具改了文件、一轮结束时刷新。 @param {string} workspace */
function useGitStatus(workspace) {
  const [status, setStatus] = useState(/** @type {any} */ (null));
  const [tick, setTick] = useState(0);
  const revision = fsRevision.value;
  useEffect(() => {
    if (!workspace) {
      setStatus(null);
      return;
    }
    let live = true;
    getJson(`/api/git/status?${query({ workspace })}`).then(
      (data) => live && setStatus(data),
      () => live && setStatus(null),
    );
    return () => {
      live = false;
    };
  }, [workspace, revision, tick]);
  return { status, refresh: () => setTick((n) => n + 1) };
}

/** @param {any} view @param {string|null} taskId */
function stopTask(view, taskId) {
  if (!taskId) return;
  rpc("task.stop", { session_id: view.id, task_id: taskId }).catch((error) => toast(error.message, "error"));
}

/** 暂停立即生效（打断在跑的一轮）；继续在忙时排进队列。 @param {any} view @param {"pause"|"resume"} action */
function goalCommand(view, action) {
  const params = { session_id: view.id, text: `/goal ${action}`, ...(action === "pause" ? { delivery: "startNow" } : {}) };
  rpc("turn.submit", params).catch((error) => toast(error.message, "error"));
}

/** 浏览器操作的手动暂停 / 继续。 @param {any} view @param {"pause"|"resume"} action */
function browserCommand(view, action) {
  rpc(action === "pause" ? "browser.pause" : "browser.resume", { session_id: view.id }).catch((error) =>
    toast(error.message, "error"),
  );
}

/**
 * 可折叠的一节：标题后面跟着 `trailing`（收起时常显示摘要）。`open` 给定时由外面控制。
 * @param {{id:string,title:string,trailing?:(open:boolean)=>any,open?:boolean,onOpenChange?:(open:boolean)=>void,defaultOpen?:boolean,separated?:boolean,scroll?:string,children:any}} props
 */
function Section({ id, title, trailing, open: controlled, onOpenChange, defaultOpen = true, separated, scroll, children }) {
  const [own, setOwn] = useState(defaultOpen);
  const open = controlled ?? own;
  const toggle = () => {
    if (controlled === undefined) setOwn(!open);
    onOpenChange?.(!open);
  };
  const tail = trailing?.(open);
  return html`<section class=${"sp-section" + (separated ? " separated" : "")} data-section=${id}>
    <div class="sp-section-head">
      <button class="sp-section-trigger" aria-expanded=${open} onClick=${toggle}>
        <span class="sp-section-title">${title}</span>
        <${Icon} name=${open ? "chevron-down" : "chevron-right"} class="sp-chev" />
      </button>
      ${tail ? html`<div class="sp-trailing">${tail}</div>` : null}
    </div>
    ${open ? html`<div class=${"sp-section-body" + (scroll ? ` sp-scroll ${scroll}` : "")}>${children}</div>` : null}
  </section>`;
}

/** @param {{added:number,removed:number}} props */
function Lines({ added, removed }) {
  return html`<span class="sp-lines"><span class="add">+${added}</span> <span class="del">-${removed}</span></span>`;
}

/** @param {{git:NonNullable<PanelModel["git"]>,status:any,workspace:string,refresh:()=>void,separated:boolean}} props */
function GitSection({ git, status, workspace, refresh, separated }) {
  const branchButton = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const [branchOpen, setBranchOpen] = useState(false);
  const primary = gitPrimaryAction(git);
  const commitOrPush = () => {
    if (primary === "commit") {
      openModal(t("statusPanel.commitTitle"), () => html`<${CommitBox} workspace=${workspace} status=${status} refresh=${refresh} onDone=${closeModal} />`);
      return;
    }
    openPushDialog({ workspace, status, refresh });
  };
  return html`<${Section}
    id="environment"
    title=${t("statusPanel.environment")}
    separated=${separated}
    trailing=${(/** @type {boolean} */ open) => (open ? null : html`<${Lines} added=${git.added} removed=${git.removed} />`)}
  >
    <button class="sp-row" onClick=${() => openFileChanges()}>
      <${Icon} name="file-diff" />
      <span class="sp-row-text">${t("statusPanel.changes")}</span>
      <${Lines} added=${git.added} removed=${git.removed} />
    </button>
    <button class="sp-row" ref=${branchButton} aria-expanded=${branchOpen} onClick=${() => setBranchOpen(!branchOpen)}>
      <${Icon} name="git-branch" />
      <span class="sp-row-text">${git.branch || t("git.detached")}</span>
      <${Icon} name="chevron-down" class="sp-row-chev" />
    </button>
    ${branchOpen
      ? html`<${Floating} anchor=${branchButton.current} side="left" align="start" class="sp-branch-menu" onDismiss=${() => setBranchOpen(false)}>
          <${BranchList} workspace=${workspace} status=${status} refresh=${refresh} onDone=${() => setBranchOpen(false)} />
        <//>`
      : null}
    <button class="sp-row" onClick=${commitOrPush}>
      <${Icon} name=${primary === "push" ? "arrow-up-from-line" : "git-commit"} />
      <span class="sp-row-text">${t("statusPanel.commitOrPush")}</span>
    </button>
  <//>`;
}

/** 目标一节。侧栏的「状态」标签也用它。 @param {{view:any,model:PanelModel,separated:boolean}} props */
export function GoalSection({ view, model, separated }) {
  const goal = model.goal;
  const phase = model.phase;
  const running = goalRunning(phase);
  const now = useNow(running && goal?.activeRunStartedAtMs != null);
  const rows = goalIterations(goal, view.goalChecks.value, view.goalTodos.value);
  const elapsed = goalElapsed(goal, phase, now);
  const action = running
    ? html`<button
        class="sp-icon-btn"
        data-goal-action="pause"
        aria-label=${t("statusPanel.pauseGoal")}
        data-tip=${t("statusPanel.pauseGoal")}
        onClick=${() => goalCommand(view, "pause")}
      >
        <${Icon} name="pause" />
      </button>`
    : phase === "paused"
      ? html`<button
          class="sp-icon-btn"
          data-goal-action="resume"
          aria-label=${t("statusPanel.resumeGoal")}
          data-tip=${t("statusPanel.resumeGoal")}
          onClick=${() => goalCommand(view, "resume")}
        >
          <${Icon} name="play" />
        </button>`
      : phase === "verified"
        ? html`<span class="sp-goal-done" role="img" aria-label=${t("statusPanel.goalComplete")}><${Icon} name="circle-check-big" /></span>`
        : phase === "limited"
          ? html`<span>${t("goal.status.budget_limited")}</span>`
          : null;
  return html`<${Section}
    id="goal"
    title=${t("statusPanel.goal")}
    separated=${separated}
    scroll="cap-48"
    trailing=${() => html`<span class="sp-num" data-goal-elapsed-seconds=${elapsed}>${formatDuration(elapsed, t)}</span>
      ${action ? html`<span>·</span>${action}` : null}`}
  >
    ${rows.map((row) => {
      const title = row.title ?? t("statusPanel.goalIteration", { count: row.iteration });
      return html`<div key=${row.iteration} class="sp-goal-row" data-goal-iteration=${row.iteration} title=${title}>
        ${row.completed ? html`<span class="sp-iter-badge">${row.iteration}</span>` : html`<${Icon} name="goal" class="sp-goal-icon" />`}
        <p class="sp-goal-text">${title}</p>
        ${row.totalCount > 0 ? html`<span class="sp-count">${row.completedCount}/${row.totalCount}</span>` : null}
      </div>`;
    })}
  <//>`;
}

/** 浏览器操作面板：agent 标签页 URL、暂停/继续（没开浏览器就不渲染）。 @param {{view:any,separated:boolean}} props */
function BrowserSection({ view, separated }) {
  const browser = view.browser.value;
  if (!browser?.url && browser?.state !== "paused") return null;
  const paused = browser.state === "paused";
  const action = html`<button
    class="sp-icon-btn"
    data-browser-action=${paused ? "resume" : "pause"}
    aria-label=${paused ? t("statusPanel.resumeBrowser") : t("statusPanel.pauseBrowser")}
    data-tip=${paused ? t("statusPanel.resumeBrowser") : t("statusPanel.pauseBrowser")}
    onClick=${() => browserCommand(view, paused ? "resume" : "pause")}
  >
    <${Icon} name=${paused ? "play" : "pause"} />
  </button>`;
  return html`<${Section}
    id="browser"
    title=${t("statusPanel.browser")}
    separated=${separated}
    scroll="cap-48"
    trailing=${() => action}
  >
    <div class="sp-goal-row" title=${browser.url ?? ""}>
      <${Icon} name="globe" class="sp-goal-icon" />
      <p class="sp-goal-text">${browser.url ?? ""}</p>
      ${paused ? html`<span class="sp-count">${t("statusPanel.browserPaused")}</span>` : null}
    </div>
  <//>`;
}

/** 会话里的计划。侧栏的「状态」标签也用它。 @param {{plans:PanelModel["plans"],separated:boolean}} props */
export function PlansSection({ plans, separated }) {
  return html`<${Section} id="plans" title=${t("statusPanel.plans")} separated=${separated} scroll="cap-48">
    <ul class="sp-list">
      ${plans.map((plan) => {
        const title = plan.title || t("statusPanel.planFallback");
        return html`<li key=${plan.index}>
          <button class="sp-row" aria-label=${t("statusPanel.openPlan", { title })} onClick=${() => openPlan(plan.index, title)}>
            <${Icon} name="list-checks" class="subtle" />
            <span class="sp-row-text">${title}</span>
          </button>
        </li>`;
      })}
    </ul>
  <//>`;
}

/** @param {{todo:any}} props */
function TodoRow({ todo }) {
  const icon = todo.status === "completed" ? "circle-check" : todo.status === "in_progress" ? "arrow-right" : "circle";
  return html`<li class=${"sp-todo " + todo.status} data-plan-status=${todo.status}>
    <${Icon} name=${icon} class="sp-todo-icon" />
    <span class="sp-todo-text" title=${todo.content}>${todo.content}</span>
  </li>`;
}

/**
 * 折叠起来的一段待办：悬停一会儿在左边弹出完整列表。
 * @param {{group:"preceding"|"following",todos:any[],open:boolean,onOpenChange:(open:boolean)=>void}} props
 */
function TodoFold({ group, todos, open, onOpenChange }) {
  const trigger = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const timer = useRef(0);
  const label = t(foldLabelKey(group, todos), { count: todos.length });
  const later = (/** @type {boolean} */ next) => {
    clearTimeout(timer.current);
    timer.current = window.setTimeout(() => onOpenChange(next), next ? HOVER_OPEN_MS : HOVER_CLOSE_MS);
  };
  useEffect(() => () => clearTimeout(timer.current), []);
  return html`<li>
    <button
      ref=${trigger}
      class="sp-row sp-fold"
      aria-expanded=${open}
      data-status-todo-preview-trigger=${group}
      onPointerEnter=${() => later(true)}
      onPointerLeave=${() => later(false)}
      onClick=${() => {
        clearTimeout(timer.current);
        onOpenChange(!open);
      }}
    >
      <${Icon} name="chevron-left" />
      <span class="sp-row-text">${label}</span>
    </button>
    ${open
      ? html`<${Floating}
          anchor=${trigger.current}
          side="left"
          align="start"
          class="sp-hovercard"
          onPointerEnter=${() => later(true)}
          onPointerLeave=${() => later(false)}
          onDismiss=${() => onOpenChange(false)}
        >
          <p class="sp-hovercard-head">${label}</p>
          <ul class="sp-hovercard-list">
            ${todos.map((todo, index) => html`<${TodoRow} key=${index} todo=${todo} />`)}
          </ul>
        <//>`
      : null}
  </li>`;
}

/** 待办超过 6 条时只展开当前附近的 3 条，前后各折成一行。 @param {{todos:any[]}} props */
function TodoList({ todos }) {
  const [open, setOpen] = useState(/** @type {"preceding"|"following"|null} */ (null));
  const parts = compactTodos(todos);
  const toggle = (/** @type {"preceding"|"following"} */ group, /** @type {boolean} */ next) =>
    setOpen((current) => (next ? group : current === group ? null : current));
  return html`<ul class="sp-todos">
    ${parts.compact && parts.preceding.length
      ? html`<${TodoFold} group="preceding" todos=${parts.preceding} open=${open === "preceding"} onOpenChange=${(/** @type {boolean} */ v) => toggle("preceding", v)} />`
      : null}
    ${parts.focus.map((todo, index) => html`<${TodoRow} key=${index} todo=${todo} />`)}
    ${parts.compact && parts.following.length
      ? html`<${TodoFold} group="following" todos=${parts.following} open=${open === "following"} onOpenChange=${(/** @type {boolean} */ v) => toggle("following", v)} />`
      : null}
  </ul>`;
}

/** @param {{todos:any[],separated:boolean}} props */
function ProgressSection({ todos, separated }) {
  const { completed, total } = todoCounts(todos);
  const done = total > 0 && completed >= total;
  // 待办一变就收起悬停预览
  const signature = todos.map((todo) => `${todo.content}\u0000${todo.status}`).join("\u0001");
  return html`<${Section}
    id="todo"
    title=${t("statusPanel.todo")}
    separated=${separated}
    scroll="cap-80"
    trailing=${() => html`<span class=${"sp-num" + (done ? " success" : " subtle")}>${completed}/${total}</span>`}
  >
    <${TodoList} key=${signature} todos=${todos} />
  <//>`;
}

/**
 * 一行在跑的后台任务。`onOpen` 给定时整行可点。
 * @param {{icon:string,title:string,elapsed:string,onOpen?:(()=>void)|null,openLabel?:string,onStop?:(()=>void)|null}} props
 */
function RunningRow({ icon, title, elapsed, onOpen, openLabel, onStop }) {
  return html`<li class=${"sp-run" + (onOpen ? " clickable" : "")}>
    ${onOpen ? html`<button class="sp-run-open" aria-label=${openLabel} onClick=${onOpen}></button>` : null}
    <${Icon} name=${icon} class="sp-run-icon" />
    <div class="sp-run-body">
      <p class="sp-run-title">${title}</p>
      <div class="sp-run-meta">
        <span class="sp-num subtle">${elapsed}</span>
        ${onStop
          ? html`<button
              class="sp-stop"
              aria-label=${t("statusPanel.stopTask")}
              onClick=${(/** @type {MouseEvent} */ e) => {
                e.stopPropagation();
                onStop();
              }}
            >
              <${Icon} name="square" />${t("statusPanel.stop")}
            </button>`
          : null}
      </div>
    </div>
  </li>`;
}

/** @param {{view:any,rows:PanelModel["bash"],open:boolean,onOpenChange:(open:boolean)=>void,separated:boolean}} props */
function TerminalsSection({ view, rows, open, onOpenChange, separated }) {
  const now = useNow(rows.length > 0);
  const longest = formatDuration(Math.max(1, Math.floor(longestRunning(rows, now) / 1000)), t);
  return html`<${Section}
    id="terminal"
    title=${t("statusPanel.terminals")}
    open=${open}
    onOpenChange=${onOpenChange}
    separated=${separated}
    scroll="cap-48"
    trailing=${(/** @type {boolean} */ isOpen) =>
      isOpen
        ? html`<span>${t("statusPanel.runningInBackground", { count: rows.length })}</span>`
        : html`<span class="sp-trunc">${longest}</span><span>·</span><span>${t("statusPanel.backgroundMini", { count: rows.length })}</span>`}
  >
    <ul class="sp-list">
      ${rows.map(
        (row) => html`<${RunningRow}
          key=${row.id}
          icon="square-terminal"
          title=${row.title}
          elapsed=${formatRunning(row.startedAt ? now - row.startedAt : 0, t)}
          onStop=${() => stopTask(view, row.taskId)}
        />`,
      )}
    </ul>
  <//>`;
}

/** @param {{view:any,rows:PanelModel["agents"],ended:number,open:boolean,onOpenChange:(open:boolean)=>void,separated:boolean}} props */
function AgentsSection({ view, rows, ended, open, onOpenChange, separated }) {
  const now = useNow(rows.length > 0);
  const longest = formatDuration(Math.max(1, Math.floor(longestRunning(rows, now) / 1000)), t);
  const count = t("statusPanel.runningAgents", { count: rows.length });
  return html`<${Section}
    id="agent"
    title=${t("statusPanel.agents")}
    open=${open}
    onOpenChange=${onOpenChange}
    separated=${separated}
    scroll="cap-48"
    trailing=${(/** @type {boolean} */ isOpen) =>
      !rows.length
        ? null
        : isOpen
          ? html`<span>${count}</span>`
          : html`<span class="sp-trunc">${longest}</span><span>·</span><span>${count}</span>`}
  >
    <ul class="sp-list">
      ${rows.map(
        (row) => html`<${RunningRow}
          key=${row.id}
          icon="bot"
          title=${row.title}
          elapsed=${formatRunning(row.startedAt ? now - row.startedAt : 0, t)}
          onOpen=${row.callId ? () => openSubagent(row.callId, row.title, row.prompt) : null}
          openLabel=${t("statusPanel.openSubagent")}
          onStop=${row.taskId ? () => stopTask(view, row.taskId) : null}
        />`,
      )}
    </ul>
    ${ended > 0
      ? html`<div class=${"sp-ended" + (rows.length ? " separated" : "")}>
          <button class="sp-row" onClick=${() => openSubagents()}>
            <${Icon} name="circle-check" class="subtle" />
            <span>${t("statusPanel.endedAgents")}</span>
            <span class="sp-ended-count">${ended}</span>
            <${Icon} name="chevron-right" class="subtle" />
          </button>
        </div>`
      : null}
  <//>`;
}

/** 收起时的胶囊：挑一件最值得看的事，点一下展开。 @param {{model:PanelModel}} props */
function Capsule({ model }) {
  const pick = pickCapsule(model);
  if (!pick) return null;
  /** @type {[string,string,any]} */
  let shown;
  switch (pick.kind) {
    case "todo":
      shown = ["arrow-right", "", html`<span class="sp-trunc">${pick.text}</span>`];
      break;
    case "goal":
      shown = ["goal", "", html`<span class="sp-trunc">${pick.text}</span>`];
      break;
    case "git":
      shown = [
        "file-diff",
        "",
        html`<span class="sp-trunc">${t("statusPanel.changes")}</span><span class="add">+${pick.added}</span><span class="del">-${pick.removed}</span>`,
      ];
      break;
    case "done":
      shown = ["circle-check", "success", html`<span class="sp-trunc">${pick.text}</span>`];
      break;
    case "progress":
      shown = ["list-checks", "subtle", html`<span class="sp-trunc">${t("statusPanel.todo")}</span><span class="subtle">${pick.completed}/${pick.total}</span>`];
      break;
    case "plan":
      shown = ["list-checks", "", html`<span class="sp-trunc">${pick.text || t("statusPanel.planFallback")}</span>`];
      break;
    default:
      shown = [
        pick.icon || "activity",
        "",
        html`<span class="sp-nowrap">${pick.agents ? t("statusPanel.runningAgents", { count: pick.count }) : t("statusPanel.backgroundMini", { count: pick.count })}</span>`,
      ];
  }
  const [icon, tone, body] = shown;
  const label = t("statusPanel.showPanel");
  return html`<button class="sp-capsule" aria-label=${label} data-tip=${label} data-tip-side="left" onClick=${() => (panelOverride.value = "panel")}>
    <span class="sp-capsule-icon">
      <${Icon} name=${icon} class=${"sp-capsule-main " + tone} />
      <${Icon} name="maximize-2" class="sp-capsule-hover" />
    </span>
    ${body}
  </button>`;
}

/** @param {{view:import("../chat/model.js").SessionView}} props */
export function StatusPanel({ view }) {
  const root = useRef(/** @type {HTMLDivElement|null} */ (null));
  const [wide, setWide] = useState(false);
  const [terminalOpen, setTerminalOpen] = useState(false);
  const [agentOpen, setAgentOpen] = useState(false);
  const workspace = view.workspace.value;
  const git = useGitStatus(workspace);
  const model = panelModel({
    git: git.status,
    goal: view.goal.value,
    checks: view.goalChecks.value,
    goalTodos: view.goalTodos.value,
    todos: view.todos.value,
    items: view.items.value,
    tasks: view.tasks.value,
    subagents: view.subagents.value,
    turnStartedAt: view.turnStartedAt.value,
  });
  const variant = panelOverride.value ?? "auto";
  const browser = view.browser.value;
  const shown = model.hasContent || !!browser?.url || browser?.state === "paused";
  const expanded = variant === "panel" || (variant === "auto" && wide);

  // 宽度看对话区（面板的父元素），侧栏、右侧面板开合都会变
  useLayoutEffect(() => {
    const host = root.current?.parentElement;
    if (!host) return;
    const update = () => setWide(host.clientWidth >= WIDE);
    update();
    const observer = new ResizeObserver(update);
    observer.observe(host);
    return () => observer.disconnect();
  }, [shown]);
  useEffect(() => {
    panelShift.value = shown && variant !== "mini" && wide;
  }, [shown, variant, wide]);
  useEffect(() => () => {
    panelShift.value = false;
  }, []);
  // 没有在跑的就收起来：下次有新任务时默认还是收着
  useEffect(() => {
    if (!model.bash.length) setTerminalOpen(false);
  }, [model.bash.length]);
  useEffect(() => {
    if (!model.agents.length) setAgentOpen(false);
  }, [model.agents.length]);

  if (!shown) return null;

  const sections = [];
  if (model.git && git.status) {
    sections.push((/** @type {boolean} */ separated) =>
      html`<${GitSection} key="git" git=${model.git} status=${git.status} workspace=${workspace} refresh=${git.refresh} separated=${separated} />`,
    );
  }
  if (model.goal) sections.push((/** @type {boolean} */ separated) => html`<${GoalSection} key="goal" view=${view} model=${model} separated=${separated} />`);
  sections.push((/** @type {boolean} */ separated) => html`<${BrowserSection} key="browser" view=${view} separated=${separated} />`);
  if (model.plans.length) sections.push((/** @type {boolean} */ separated) => html`<${PlansSection} key="plans" plans=${model.plans} separated=${separated} />`);
  if (model.todos) sections.push((/** @type {boolean} */ separated) => html`<${ProgressSection} key="todo" todos=${model.todos} separated=${separated} />`);
  if (model.bash.length) {
    sections.push((/** @type {boolean} */ separated) =>
      html`<${TerminalsSection} key="terminal" view=${view} rows=${model.bash} open=${terminalOpen} onOpenChange=${setTerminalOpen} separated=${separated} />`,
    );
  }
  if (model.agents.length || model.endedAgents > 0) {
    sections.push((/** @type {boolean} */ separated) =>
      html`<${AgentsSection}
        key="agent"
        view=${view}
        rows=${model.agents}
        ended=${model.endedAgents}
        open=${agentOpen}
        onOpenChange=${setAgentOpen}
        separated=${separated}
      />`,
    );
  }

  const showModeMenu = (/** @type {MouseEvent} */ e) => {
    const box = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    openMenu({ x: box.right - 176, y: box.bottom + 4 }, [
      { label: t("statusPanel.displayModeAuto"), checked: panelOverride.peek() === null, run: () => (panelOverride.value = null) },
    ]);
  };
  const modeLabel = t("statusPanel.displayMode");
  const miniLabel = t("statusPanel.showMini");
  return html`<div ref=${root} class="sp-wrap">
    <aside
      class=${"sp " + (expanded ? "expanded" : "mini")}
      aria-label=${t("statusPanel.title")}
      data-display-mode=${variant}
      data-goal-status=${model.goal?.status}
      data-running-terminal-count=${model.bash.length}
      data-running-agent-count=${model.agents.length}
    >
      ${expanded
        ? html`<div class="sp-head-actions">
              <button class="sp-icon-btn" aria-label=${modeLabel} aria-haspopup="menu" data-tip=${modeLabel} data-tip-side="left" onClick=${showModeMenu}>
                <${Icon} name="ellipsis" />
              </button>
              <button class="sp-icon-btn" aria-label=${miniLabel} data-tip=${miniLabel} data-tip-side="left" onClick=${() => (panelOverride.value = "mini")}>
                <${Icon} name="minimize-2" />
              </button>
            </div>
            <div class="sp-content">${sections.map((section, index) => section(index > 0))}</div>`
        : html`<${Capsule} model=${model} />`}
    </aside>
  </div>`;
}
