// @ts-check
// 工具名归类与入参读取：规范名（Bash、Read…）优先，也认旧的小写名和 `path` 字段。

const KINDS = /** @type {Record<string,string>} */ ({
  read: "read",
  read_file: "read",
  notebookread: "read",
  grep: "search",
  glob: "search",
  websearch: "search",
  web_search: "search",
  ls: "list",
  list_dir: "list",
  edit: "edit",
  multiedit: "edit",
  write: "edit",
  write_file: "edit",
  edit_file: "edit",
  notebookedit: "edit",
  apply_patch: "edit",
  bash: "execute",
  shell: "execute",
  bashoutput: "execute",
  killshell: "execute",
  webfetch: "web",
  web_fetch: "web",
  browsernavigate: "browser",
  browsersnapshot: "browser",
  browserclick: "browser",
  browsertype: "browser",
  browserscroll: "browser",
  browserscreenshot: "browser",
  todowrite: "todo",
  todo_write: "todo",
  todo: "todo",
  skill: "skill",
  agent: "agent",
  task: "agent",
  askuserquestion: "ask",
  ask_user_question: "ask",
  exitplanmode: "plan",
  exit_plan_mode: "plan",
  enterplanmode: "plan",
});

/** @param {string} name */
export function toolKind(name) {
  if (name.startsWith("mcp__")) return "mcp";
  return KINDS[name.toLowerCase()] || "other";
}

/** 时间线分组：连续的同类调用折叠。 @param {string} kind */
export function groupOf(kind) {
  if (kind === "read" || kind === "search" || kind === "list" || kind === "web") return "explore";
  if (kind === "execute") return "execute";
  if (kind === "edit") return "changes";
  return null;
}

/** @param {any} input */
export function inputPath(input) {
  const value = input?.file_path ?? input?.path ?? input?.notebook_path;
  return typeof value === "string" ? value : "";
}

/** @param {string} path */
export function baseName(path) {
  return path.replace(/\/+$/, "").split("/").pop() || path;
}

/** @param {string} name */
export function isWriteTool(name) {
  const lower = name.toLowerCase();
  return lower === "write" || lower === "write_file";
}

/** @param {string} name */
export function isDeleteInput(name, input) {
  return isWriteTool(name) && input?.delete === true;
}

/**
 * 子代理结果外层的回传框架是给模型看的：去掉框架首行、每行两格缩进与末尾的 agentId / 用量。
 * @param {string} output
 */
export function unframedHandback(output) {
  if (!output.startsWith("[Subagent hand-back] ")) return output;
  const lines = output.split("\n").slice(1);
  const report = [];
  for (const line of lines) {
    if (!line.startsWith("  ") && line !== "") break;
    report.push(line.slice(2));
  }
  return report.join("\n");
}
