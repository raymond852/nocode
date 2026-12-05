// @ts-check
// 浮动状态面板的纯逻辑：各分区的内容、待办折叠、目标迭代、胶囊挑选与时长格式。
// 不碰 DOM，也不 import signal 库：条目上的 signal 只读 `.value`，node 里用 `{value}` 就能测。
import { toolKind } from "./toolkind.js";

/** 待办多于这么多条时只展开当前附近的几条，两头折叠。 */
const COMPACT_LIMIT = 6;
const FOCUS_SIZE = 3;
/** 校验给的默认下一步，不当迭代标题。 */
const CONTINUE_GOAL = "Continue verifying and completing the goal.";

/**
 * @typedef {{content:string,status:string,activeForm?:string}} Todo
 * @typedef {{target_id:string,verification_id:string,goal_iteration:number,status:string,passed?:boolean,reason?:string,next_action?:string,anchor_message_id?:string}} GoalCheck
 * @typedef {"active"|"verifying"|"notSatisfied"|"paused"|"verified"|"limited"} GoalPhase
 * @typedef {{iteration:number,title:string|null,items:Todo[],completedCount:number,totalCount:number,completed:boolean}} GoalRow
 * @typedef {{index:number,markdown:string,title:string|null,done:boolean}} PlanEntry
 * @typedef {{id:string,taskId:string,title:string,startedAt:number}} RunningBash
 * @typedef {{id:string,callId:string,title:string,prompt:string,startedAt:number|null,taskId:string|null}} RunningAgent
 * @typedef {{added:number,removed:number,branch:string|null,upstream:string|null,ahead:number,behind:number,dirty:boolean}} GitLines
 */

/** @param {Todo[]} todos */
export function compactTodos(todos) {
  if (todos.length <= COMPACT_LIMIT) return { compact: false, preceding: [], focus: todos, following: [] };
  const running = todos.findIndex((todo) => todo.status === "in_progress");
  const open = todos.findIndex((todo) => todo.status !== "completed");
  const anchor = running >= 0 ? running : open >= 0 ? open : Math.max(0, todos.length - FOCUS_SIZE);
  const start = Math.max(0, Math.min(anchor, todos.length - FOCUS_SIZE));
  const end = Math.min(todos.length, start + FOCUS_SIZE);
  return { compact: true, preceding: todos.slice(0, start), focus: todos.slice(start, end), following: todos.slice(end) };
}

/** 折叠行的文案键：前面全完成叫「已完成」，后面全未开始叫「待处理」。 @param {"preceding"|"following"} group @param {Todo[]} todos */
export function foldLabelKey(group, todos) {
  if (group === "preceding") {
    return todos.every((todo) => todo.status === "completed") ? "statusPanel.todoCompletedFold" : "statusPanel.todoEarlierFold";
  }
  return todos.every((todo) => todo.status === "pending") ? "statusPanel.todoWaitingFold" : "statusPanel.todoLaterFold";
}

/** @param {Todo[]} todos */
export function todoCounts(todos) {
  const completed = todos.filter((todo) => todo.status === "completed").length;
  return { completed, total: todos.length };
}

const PLAN_HEADING = /^\s{0,3}#(?!#)\s+(.+?)\s*#*\s*$/m;
const LINE_PREFIX = /^\s{0,3}(?:#{1,6}\s+|>\s*|[-*+]\s+)/;

/** 计划标题：第一个一级标题，没有就取第一行非空文本（去掉 markdown 前缀）。 @param {string} markdown */
function planTitle(markdown) {
  const heading = PLAN_HEADING.exec(markdown)?.[1]?.trim();
  if (heading) return heading;
  for (const line of markdown.split(/\r?\n/)) {
    const text = line.replace(LINE_PREFIX, "").trim();
    if (text) return text;
  }
  return null;
}

/** @param {string} name */
function isExitPlan(name) {
  return toolKind(name) === "plan" && /^exit_?plan_?mode$/i.test(name);
}

/** @param {any} input */
function planMarkdown(input) {
  if (typeof input === "string") return input.trim();
  for (const field of ["plan", "text", "content"]) {
    const value = input?.[field];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  return "";
}

/** 会话里的计划（ExitPlanMode 的入参），按出现顺序；`index` 是第几个计划，计划标签据此找回它。 @param {any[]} items 时间线条目 */
export function planEntries(items) {
  /** @type {PlanEntry[]} */
  const plans = [];
  for (const item of items) {
    if (item.kind !== "tool" || !isExitPlan(item.name)) continue;
    const markdown = planMarkdown(item.input.value);
    if (!markdown) continue;
    plans.push({ index: plans.length, markdown, title: planTitle(markdown), done: item.status.value !== "running" });
  }
  return plans;
}

/** 面板「计划」分区：结束了的计划，新的在前。待批准的还在跑，不列。 @param {any[]} items */
function sessionPlans(items) {
  return planEntries(items)
    .filter((plan) => plan.done)
    .reverse();
}

/** 下一次校验的迭代号，和服务端的 next_goal_iteration 一样：校验推进迭代，取消、出错的也算。 @param {GoalCheck[]} checks */
export function nextIteration(checks) {
  return checks.reduce((max, check) => Math.max(max, check.goal_iteration || 0), 0) + 1;
}

/**
 * 转录里各次迭代最后一次写下的待办。校验锚在当时最后一条 assistant 消息上：
 * 它和之前的待办属于这一次迭代，之后的属于下一次。目标建立之前的消息不算。
 * @param {any[]} messages 订阅快照的转录
 * @param {any} goal
 * @param {GoalCheck[]} checks
 * @returns {Map<number,Todo[]>}
 */
export function goalTodosFromTranscript(messages, goal, checks) {
  /** @type {Map<number,Todo[]>} */
  const byIteration = new Map();
  if (!goal) return byIteration;
  const created = goal.time?.created || 0;
  /** @type {Map<string,number>} */
  const anchors = new Map();
  for (const check of checks) {
    if (check.anchor_message_id) anchors.set(check.anchor_message_id, check.goal_iteration);
  }
  let iteration = 1;
  for (const message of messages) {
    if (message.role !== "assistant") continue;
    const at = Date.parse(message.meta?.timestamp ?? "") || 0;
    if (at && at < created) continue;
    const content = Array.isArray(message.content) ? message.content : [];
    for (const block of content) {
      if (block?.type === "tool_use" && toolKind(block.name) === "todo" && Array.isArray(block.input?.todos)) {
        byIteration.set(iteration, block.input.todos);
      }
    }
    const checked = anchors.get(message.meta?.id);
    if (checked) iteration = Math.max(iteration, checked + 1);
  }
  return byIteration;
}

/** 面板上的目标阶段：服务端只有 active / paused / budget_limited / complete，校验进度从校验记录看。 @param {any} goal @param {GoalCheck[]} checks @returns {GoalPhase|null} */
function goalPhase(goal, checks) {
  if (!goal) return null;
  if (goal.status === "complete") return "verified";
  if (goal.status === "paused") return "paused";
  if (goal.status === "budget_limited") return "limited";
  const last = checks[checks.length - 1];
  if (last?.status === "started") return "verifying";
  if (last?.status === "completed" && last.passed === false) return "notSatisfied";
  return "active";
}

/** 在跑：计时、可暂停。 @param {GoalPhase|null} phase */
export function goalRunning(phase) {
  return phase === "active" || phase === "verifying" || phase === "notSatisfied";
}

/** 目标标题：摘要标题，没有就用目标原文。 @param {any} goal */
function goalTitle(goal) {
  return goal?.summaryTitle?.trim() || goal?.objective?.trim() || null;
}

/** @param {string|undefined} action */
function nextActionTitle(action) {
  const text = action?.trim();
  return !text || text === CONTINUE_GOAL ? null : text;
}

/**
 * 目标的迭代行：第一次用目标标题，之后用上一次校验给的下一步。全部待办完成的行排在前面。
 * @param {any} goal
 * @param {GoalCheck[]} checks
 * @param {Map<number,Todo[]>} todosByIteration
 * @returns {GoalRow[]}
 */
export function goalIterations(goal, checks, todosByIteration) {
  /** @type {Map<number,GoalCheck>} */
  const byIteration = new Map();
  for (const check of checks) byIteration.set(check.goal_iteration, check);
  const last = checks[checks.length - 1];
  let current = 1;
  if (last) {
    // 校验中、已通过：还在这一次；没通过、被取消或出错：工作已经进入下一次
    const settled = last.status === "started" || goal.status === "complete" || (last.status === "completed" && last.passed === true);
    current = settled ? last.goal_iteration : last.goal_iteration + 1;
  }
  const count = Math.max(1, current, nextIteration(checks) - 1, ...todosByIteration.keys());
  /** @type {GoalRow[]} */
  const rows = [];
  for (let iteration = 1; iteration <= count; iteration += 1) {
    const items = todosByIteration.get(iteration) || [];
    const completedCount = items.filter((todo) => todo.status === "completed").length;
    const title = iteration === 1 ? goalTitle(goal) : nextActionTitle(byIteration.get(iteration - 1)?.next_action);
    rows.push({
      iteration,
      title,
      items,
      completedCount,
      totalCount: items.length,
      completed: items.length > 0 && completedCount >= items.length,
    });
  }
  return rows.sort((a, b) => (a.completed === b.completed ? a.iteration - b.iteration : a.completed ? -1 : 1));
}

/** 目标累计用时（秒）：落盘的用时加上在跑这一次已经过去的时间。 @param {any} goal @param {GoalPhase|null} phase @param {number} now */
export function goalElapsed(goal, phase, now) {
  const used = Math.max(0, Math.floor(goal?.timeUsedSeconds ?? 0));
  if (!goalRunning(phase) || goal?.activeRunStartedAtMs == null) return used;
  return used + Math.max(0, Math.floor((now - goal.activeRunStartedAtMs) / 1000));
}

/** 工作区改动行数。没有改动时不出 Git 分区。 @param {any} status /api/git/status 的结果 @returns {GitLines|null} */
function gitLines(status) {
  if (!status?.is_repo) return null;
  const files = Array.isArray(status.files) ? status.files : [];
  let added = 0;
  let removed = 0;
  for (const file of files) {
    added += file.added || 0;
    removed += file.removed || 0;
  }
  if (added + removed <= 0) return null;
  return {
    added,
    removed,
    branch: status.branch || null,
    upstream: status.upstream || null,
    ahead: status.ahead || 0,
    behind: status.behind || 0,
    dirty: files.length > 0,
  };
}

/** 「提交或推送」的主操作：有改动先提交，否则没上游或领先时推送。 @param {GitLines} git */
export function gitPrimaryAction(git) {
  if (git.dirty) return "commit";
  return git.branch && (!git.upstream || git.ahead > 0) ? "push" : "commit";
}

/** @param {any} task */
function taskRunning(task) {
  return task.status === "running" || task.status === "pending";
}

/** 运行中的后台终端，先开始的在前。 @param {any[]} tasks @returns {RunningBash[]} */
function runningBash(tasks) {
  return tasks
    .filter((task) => task.task_type === "local_bash" && taskRunning(task))
    .map((task) => ({
      id: task.task_id,
      taskId: task.task_id,
      title: task.description || task.command || task.task_id,
      startedAt: task.started_at_ms || 0,
    }))
    .sort((a, b) => a.startedAt - b.startedAt);
}

/**
 * 运行中的子 agent。后台的有任务，可以停止、开始时间看任务；前台的跟着这一轮，开始时间不知道时用这一轮的。
 * @param {any[]} subagents
 * @param {any[]} tasks
 * @param {number} turnStartedAt
 * @returns {RunningAgent[]}
 */
function runningAgents(subagents, tasks, turnStartedAt) {
  /** @type {Map<string,any>} */
  const agentTasks = new Map();
  for (const task of tasks) {
    if (task.task_type === "local_agent" && task.tool_use_id) agentTasks.set(task.tool_use_id, task);
  }
  /** @type {RunningAgent[]} */
  const rows = subagents
    .filter((entry) => entry.status === "running")
    .map((entry) => {
      const task = agentTasks.get(entry.call_id);
      return {
        id: entry.call_id,
        callId: entry.call_id,
        title: entry.description || entry.subagent_type || "",
        prompt: entry.prompt || "",
        startedAt: task?.started_at_ms || entry.startedAt || turnStartedAt || null,
        taskId: task && taskRunning(task) ? task.task_id : null,
      };
    });
  // 调用不在转录里的后台子 agent（比如分支外）也在跑，照样列出来
  const known = new Set(rows.map((row) => row.callId));
  for (const task of tasks) {
    if (task.task_type !== "local_agent" || !taskRunning(task) || known.has(task.tool_use_id)) continue;
    rows.push({
      id: task.task_id,
      callId: task.tool_use_id || "",
      title: task.description || task.agent_type || task.task_id,
      prompt: "",
      startedAt: task.started_at_ms || null,
      taskId: task.task_id,
    });
  }
  return rows.sort((a, b) => (a.startedAt ?? 0) - (b.startedAt ?? 0));
}

/**
 * 面板内容。`hasContent` 为假时整个面板不出现。
 * @param {{git:any,goal:any,checks:GoalCheck[],goalTodos:Map<number,Todo[]>,todos:Todo[],items:any[],tasks:any[],subagents:any[],turnStartedAt:number}} input
 */
export function panelModel(input) {
  const git = gitLines(input.git);
  const plans = sessionPlans(input.items);
  const todos = input.todos.length ? input.todos : null;
  const bash = runningBash(input.tasks);
  const agents = runningAgents(input.subagents, input.tasks, input.turnStartedAt);
  const endedAgents = input.subagents.filter((entry) => entry.status !== "running").length;
  const phase = goalPhase(input.goal, input.checks);
  return {
    git,
    goal: input.goal || null,
    phase,
    plans,
    todos,
    bash,
    agents,
    endedAgents,
    hasContent: !!(git || input.goal || plans.length || todos || bash.length || agents.length),
  };
}

/**
 * 胶囊里显示什么，按优先级：当前待办、在跑的目标、改动行数、已完成的目标、最后完成的待办、进度、计划、在跑的后台任务。
 * @param {ReturnType<typeof panelModel>} model
 */
export function pickCapsule(model) {
  const todos = model.todos || [];
  const current = todos.find((todo) => todo.status === "in_progress") ?? todos.find((todo) => todo.status === "pending");
  if (current) return { kind: "todo", text: current.content };
  const title = goalTitle(model.goal);
  if (title && (goalRunning(model.phase) || model.phase === "paused")) return { kind: "goal", text: title };
  if (model.git) return { kind: "git", added: model.git.added, removed: model.git.removed };
  // 预算用完停下的目标也得有个样子，否则只有它时胶囊是空的
  if (title && (model.phase === "verified" || model.phase === "limited")) return { kind: "goal", text: title };
  const done = todos.findLast((todo) => todo.status === "completed");
  if (done) return { kind: "done", text: done.content };
  if (todos.length) return { kind: "progress", ...todoCounts(todos) };
  const plan = model.plans[0];
  if (plan) return { kind: "plan", text: plan.title };
  const running = model.bash.length + model.agents.length;
  if (running > 0) {
    const icon = model.bash.length && model.agents.length ? "activity" : model.bash.length ? "square-terminal" : "bot";
    return { kind: "running", icon, count: running, agents: model.agents.length > 0 };
  }
  return null;
}

/** 区段时长：「1小时 2分 3秒」，零的单位省掉，全是零时写「0秒」。 @param {number} seconds @param {(key:string,vars?:any)=>string} t */
export function formatDuration(seconds, t) {
  const total = Math.max(0, Math.floor(seconds));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const rest = total % 60;
  const parts = [];
  if (hours > 0) parts.push(`${hours}${t("statusPanel.duration.hours")}`);
  if (minutes > 0) parts.push(`${minutes}${t("statusPanel.duration.minutes")}`);
  if (rest > 0 || !parts.length) parts.push(`${rest}${t("statusPanel.duration.seconds")}`);
  return parts.join(" ");
}

/** 一行后台任务已经跑了多久：「已运行 2 分 5 秒」。 @param {number} ms @param {(key:string,vars?:any)=>string} t */
export function formatRunning(ms, t) {
  const seconds = Math.max(1, Math.floor(ms / 1000));
  const minutes = Math.floor(seconds / 60);
  return minutes > 0
    ? t("statusPanel.elapsedMinutesSeconds", { minutes, seconds: seconds % 60 })
    : t("statusPanel.elapsedSeconds", { seconds });
}

/** 一组运行项里最久的那个跑了多少毫秒。 @param {{startedAt:number|null}[]} rows @param {number} now */
export function longestRunning(rows, now) {
  return rows.reduce((max, row) => Math.max(max, row.startedAt ? Math.max(0, now - row.startedAt) : 0), 0);
}
