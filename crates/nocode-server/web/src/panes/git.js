// @ts-check
// Git 审阅面板：改动来源、行内 diff、暂存/丢弃、提交推送、分支切换。
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query, sendJson } from "../core/api.js";
import { findOpen } from "../core/commands.js";
import { locale } from "../core/i18n.js";
import { activeWorkspace } from "../core/store.js";
import { closeModal, confirmDialog, isComposing, openModal, toast } from "../core/ui.js";
import { VirtualList } from "../core/virtual.js";
import { DiffView, MAX_ROWS, parseUnified } from "../chat/diff.js";
import { centerIn, findQuery, findScope, groupBy, normalizeQuery, paintMatches, searchText, useFindScope } from "../chat/find.js";
import { langOf } from "../chat/highlight.js";
import { activeView, changedFiles } from "../chat/model.js";
import { openFile } from "./links.js";
import { fsRevision } from "./watch.js";

const STATUS_LABEL = /** @type {Record<string,string>} */ ({
  modified: "M",
  added: "A",
  deleted: "D",
  renamed: "R",
  untracked: "U",
  conflicted: "!",
  copied: "C",
  typechange: "T",
});

/** 收起的文件行高（含行间距），和 `.git-file` 的样式对应。 */
const ROW_HEIGHT = 30;

/** 未跟踪的文件在哪个来源下都只能和空文件比。 @param {any} file @param {string} source */
function diffSource(file, source) {
  return file.kind === "untracked" ? "untracked" : source;
}

/** 展开过的 diff，按「来源 + 路径」记。状态每刷新一次换一个新的。 @typedef {{map:Map<string,any>}} DiffCache */

/** @param {any} status @param {string} source */
function filesFor(status, source) {
  const files = status?.files || [];
  if (source === "staged") return files.filter((/** @type {any} */ f) => f.index && f.index !== "." && f.index !== "?");
  if (source === "unstaged") return files.filter((/** @type {any} */ f) => f.kind === "untracked" || (f.worktree && f.worktree !== "."));
  return files;
}

/**
 * 展开的行才拉 diff。拉过的进缓存，滚出视口再滚回来不重拉；状态刷新后缓存换新的，
 * 新的 diff 到之前先显示上一份，展开的行不闪。
 * @param {{workspace:string,file:any,source:string,cache:DiffCache}} props
 */
function FileDiff({ workspace, file, source, cache }) {
  const from = diffSource(file, source);
  const key = `${from}\0${file.path}`;
  const [loaded, setLoaded] = useState(/** @type {{key:string,data:any}|null} */ (null));
  useEffect(() => {
    if (cache.map.has(key)) return;
    let live = true;
    getJson(`/api/git/diff?${query({ workspace, path: file.path, source: from })}`).then(
      (data) => {
        cache.map.set(key, data);
        if (live) setLoaded({ key, data });
      },
      (error) => live && setLoaded({ key, data: { error: error.message } }),
    );
    return () => {
      live = false;
    };
  }, [workspace, key, cache]);
  const state = cache.map.get(key) ?? (loaded?.key === key ? loaded.data : null);
  const rows = useMemo(() => (state?.diff ? parseUnified(state.diff) : []), [state]);
  if (!state) return html`<div class="pane-hint">${t("common.loading")}</div>`;
  if (state.error) return html`<div class="pane-hint error">${state.error}</div>`;
  if (!rows.length) return html`<div class="pane-hint">${t("git.noDiff")}</div>`;
  return html`<div>
    <${DiffView} rows=${rows} lang=${langOf(file.path)} />
    ${state.truncated ? html`<div class="pane-hint">${t("git.truncated")}</div>` : null}
  </div>`;
}

/** @param {{workspace:string,file:any,source:string,refresh:()=>void,open:boolean,onToggle:()=>void,cache:DiffCache}} props */
function FileRow({ workspace, file, source, refresh, open, onToggle, cache }) {
  const call = async (/** @type {string} */ op) => {
    try {
      await sendJson(`/api/git/${op}`, { workspace, paths: [file.path] });
      refresh();
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
  };
  const discard = async () => {
    const ok = await confirmDialog(t("git.discardTitle"), t("git.discardText", { path: file.path }), {
      ok: t("git.discard"),
      danger: true,
    });
    if (ok) call("discard");
  };
  const name = file.path.split("/").pop();
  const dir = file.path.slice(0, -name.length);
  const code = file.kind === "untracked" ? "U" : STATUS_LABEL[file.kind] || "M";
  return html`<div class=${"git-file" + (open ? " open" : "")} data-path=${file.path}>
    <div class="git-file-row">
      <button class="git-file-main" aria-expanded=${open} onClick=${onToggle} title=${file.path}>
        <${Icon} name=${open ? "chevron-down" : "chevron-right"} />
        <span class="git-name">${name}</span>
        <span class="git-dir">${dir}</span>
        <span class="stats"><span class="add">+${file.added ?? 0}</span> <span class="del">-${file.removed ?? 0}</span></span>
        <span class=${"git-code " + (file.kind || "")}>${code}</span>
      </button>
      <span class="git-actions">
        <button class="icon-btn" title=${t("git.open")} aria-label=${t("git.open")} disabled=${file.kind === "deleted"} onClick=${() => openFile(file.path)}><${Icon} name="file" /></button>
        ${source === "staged"
          ? html`<button class="icon-btn" title=${t("git.unstage")} aria-label=${t("git.unstage")} onClick=${() => call("unstage")}><${Icon} name="undo" /></button>`
          : source === "unstaged"
            ? html`<button class="icon-btn" title=${t("git.discard")} aria-label=${t("git.discard")} onClick=${discard}><${Icon} name="trash" /></button>
                <button class="icon-btn" title=${t("git.stage")} aria-label=${t("git.stage")} onClick=${() => call("stage")}><${Icon} name="plus" /></button>`
            : null}
      </span>
    </div>
    ${open ? html`<${FileDiff} workspace=${workspace} file=${file} source=${source} cache=${cache} />` : null}
  </div>`;
}

/** 提交框。`onDone` 在提交或推送成功后调用（状态面板的弹窗据此关闭）。 @param {{workspace:string,status:any,refresh:()=>void,onDone?:()=>void}} props */
export function CommitBox({ workspace, status, refresh, onDone }) {
  const [message, setMessage] = useState("");
  const [includeUnstaged, setIncludeUnstaged] = useState(true);
  const [busy, setBusy] = useState("");
  const commit = async (/** @type {boolean} */ push) => {
    setBusy(push ? "push" : "commit");
    try {
      const result = await sendJson("/api/git/commit", { workspace, message, include_unstaged: includeUnstaged, push });
      setMessage("");
      refresh();
      onDone?.();
      // 提交成功、推送失败：错误详情放进推送对话框，能看全、能复制
      if (result.push_error) openPushDialog({ workspace, status, refresh, error: t("git.pushAfterCommitFailed", { error: result.push_error }) });
      else toast(result.pushed ? t("git.pushedOk") : t("git.committed"));
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
    setBusy("");
  };
  const generate = async () => {
    setBusy("generate");
    try {
      const view = activeView.peek();
      const result = await sendJson("/api/git/commit-message", {
        workspace,
        locale: locale.peek(),
        provider: view?.provider.peek() || undefined,
        model: view?.model.peek() || undefined,
      });
      setMessage(result.message);
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
    setBusy("");
  };
  const empty = !status.files?.length;
  return html`<div class="git-commit">
    ${status.identity_configured === false ? html`<div class="pane-hint warning">${t("git.identityMissing")}</div>` : null}
    <textarea
      rows="3"
      aria-label=${t("git.message")}
      placeholder=${t("git.message")}
      value=${message}
      onInput=${(/** @type {any} */ e) => setMessage(e.currentTarget.value)}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && !isComposing(e) && message.trim()) commit(false);
      }}
    ></textarea>
    <label class="git-check">
      <input type="checkbox" checked=${includeUnstaged} onChange=${(/** @type {any} */ e) => setIncludeUnstaged(e.currentTarget.checked)} />
      ${t("git.includeUnstaged")}
    </label>
    <div class="git-commit-actions">
      <button class="ghost-btn" disabled=${!!busy || empty} onClick=${generate}>
        <${Icon} name="sparkles" />${busy === "generate" ? t("git.generating") : t("git.generate")}
      </button>
      <span class="spacer"></span>
      <button class="ghost-btn" disabled=${!!busy || !message.trim() || empty} onClick=${() => commit(true)}>${t("git.commitPush")}</button>
      <button class="confirm-btn" disabled=${!!busy || !message.trim() || empty} onClick=${() => commit(false)}>${t("git.commit")}</button>
    </div>
    ${status.ahead || (!status.upstream && status.branch)
      ? html`<button class="ghost-btn" disabled=${!!busy} onClick=${() => openPushDialog({ workspace, status, refresh })}>${
          status.upstream
            ? t("git.pushAhead", { count: status.ahead, upstream: status.upstream })
            : status.push_remote
              ? t("git.publishBranch", { branch: status.branch, remote: status.push_remote })
              : t("git.pushDialog.confirm")
        }</button>`
      : null}
  </div>`;
}

/**
 * 推送对话框（原版 GitPushDialog）：git 面板和状态面板共用。
 * 给了 `error` 就直接显示错误（「提交并推送」推送失败时），只留关闭。
 * @param {{workspace:string,status:any,refresh:()=>void,error?:string}} options
 */
export function openPushDialog({ workspace, status, refresh, error }) {
  openModal(t("git.pushDialog.title"), () => html`<${PushDialog} workspace=${workspace} status=${status} refresh=${refresh} initialError=${error || ""} />`);
}

/** @param {{workspace:string,status:any,refresh:()=>void,initialError:string}} props */
function PushDialog({ workspace, status, refresh, initialError }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(initialError);
  const [copied, setCopied] = useState(false);
  // 原版 canPushGitBranch：要在分支上，没上游或者有领先的提交
  const canPush = !!status.branch && (!status.upstream || status.ahead > 0);
  const push = async () => {
    setBusy(true);
    setError("");
    try {
      const result = await sendJson("/api/git/push", { workspace });
      closeModal();
      toast(t("git.pushDialog.success", { target: result.upstream || result.branch || status.branch || "" }));
      refresh();
    } catch (failure) {
      setError(t("git.pushFailed", { error: /** @type {Error} */ (failure).message }));
      setBusy(false);
    }
  };
  const copy = () =>
    navigator.clipboard.writeText(error).then(
      () => {
        setCopied(true);
        setTimeout(() => setCopied(false), 1500);
      },
      (failure) => toast(t("git.pushDialog.copyFailed", { error: failure?.message || String(failure) }), "error"),
    );
  return html`<div class="push-dialog">
    <div class="dialog-text">${t(status.upstream ? "git.pushDialog.tracked" : "git.pushDialog.untracked")}</div>
    ${error
      ? null
      : html`<div class="push-card">
          <div class="push-row">
            <span class="push-label">${t("git.pushDialog.branch")}</span>
            <span class="push-value strong"><${Icon} name="git-branch" />${status.branch || t("git.detached")}</span>
          </div>
          <div class="push-rows">
            <div class="push-row">
              <span class="push-label">${t("git.pushDialog.upstream")}</span>
              <span class="push-value">${status.upstream || t("git.pushDialog.upstreamPending")}</span>
            </div>
            <div class="push-row">
              <span class="push-label">${t("git.pushDialog.sync")}</span>
              <span class="push-value">${t("git.pushDialog.syncValue", { ahead: status.ahead || 0, behind: status.behind || 0 })}</span>
            </div>
            <div class="push-row next">
              <span class="push-label">${t("git.pushDialog.next")}</span>
              <span class="push-value"><${Icon} name="arrow-up-from-line" />${t("git.pushDialog.nextValue")}</span>
            </div>
          </div>
        </div>`}
    ${canPush || error ? null : html`<div class="push-note"><${Icon} name="circle-alert" /><span>${t("git.pushDialog.upToDate")}</span></div>`}
    ${error
      ? html`<div class="push-note"><${Icon} name="circle-alert" /><span>${t("git.pushDialog.errorSummary")}</span></div>
          <div class="push-error-head">
            <span class="push-label">${t("git.pushDialog.errorDetails")}</span>
            <button class="ghost-btn small" onClick=${copy}>${copied ? t("git.pushDialog.copied") : t("git.pushDialog.copyError")}</button>
          </div>
          <textarea class="push-error" readonly aria-label=${t("git.pushDialog.errorDetails")} value=${error}></textarea>`
      : null}
    <div class="confirm-actions">
      ${error
        ? html`<button class="confirm-btn" disabled=${busy} onClick=${closeModal}>${t("common.close")}</button>`
        : html`<button class="ghost-btn" disabled=${busy} onClick=${closeModal}>${t("common.cancel")}</button>
            <button class="confirm-btn" disabled=${busy || !canPush} onClick=${push}>
              ${busy ? html`<${Icon} name="loader" class="spin" />` : null}${t("git.pushDialog.confirm")}
            </button>`}
    </div>
  </div>`;
}

/** 被未提交的改动挡住的两种，走「先提交再切换」（原版 isGitBranchCommitAssistIssue）。 */
const ASSIST_CODES = new Set(["tracked-changes-would-be-overwritten", "untracked-changes-would-be-overwritten"]);
/** 别的原因的提示（原版 resolveGitBranchIssueMessageId）；不在表里的显示 git 的原始报错。 */
const ISSUE_MESSAGES = /** @type {Record<string,string>} */ ({
  "invalid-branch-name": "git.branchSwitcher.error.invalidBranchName",
  "branch-already-exists": "git.branchSwitcher.error.branchAlreadyExists",
  "target-branch-not-found": "git.branchSwitcher.error.targetBranchNotFound",
  "conflicts-present": "git.branchSwitcher.error.conflictsPresent",
  "operation-in-progress": "git.branchSwitcher.error.operationInProgress",
  "branch-in-other-worktree": "git.branchSwitcher.error.branchInOtherWorktree",
});

/**
 * 切换（或新建并切换）分支，照原版 useGitBranchSwitcher：真的切了才提示、刷新；被未提交的改动挡住时打开
 * 「先提交再切换」，别的原因照原版文案提示。返回切过去了没有（已经在这个分支上也算）。
 * @param {{workspace:string,branch:string,create?:boolean,refresh:()=>void}} options
 * @returns {Promise<boolean>}
 */
async function switchBranch({ workspace, branch, create = false, refresh }) {
  let result;
  try {
    result = await sendJson("/api/git/checkout", { workspace, branch, create });
  } catch (error) {
    toast(t("git.branchSwitcher.error.requestFailed", { error: /** @type {Error} */ (error).message }), "error");
    return false;
  }
  if (result.ok) {
    if (result.changed) {
      toast(t(result.created ? "git.branchSwitcher.toast.createSuccess" : "git.branchSwitcher.toast.switchSuccess", { branchName: result.branch }));
      refresh();
    }
    return true;
  }
  const issue = result.issue || {};
  if (ASSIST_CODES.has(issue.code)) {
    await openSwitchAssist({ workspace, branch: result.branch, issue, refresh });
    return false;
  }
  const key = ISSUE_MESSAGES[issue.code];
  toast(key ? t(key) : issue.detail?.trim() || t("git.branchSwitcher.error.unknown"), "error");
  return false;
}

/**
 * 「先提交再切换」要用的（原版 buildGitBranchSwitchAssistState）：要切去的分支、挡住的原因、现在的全部改动和提交身份。
 * `identity` 为 null 是没读到，当作配好了。
 * @typedef {{workspace:string,branch:string,issue:any,current:string|null,files:any[],identity:boolean|null,refresh:()=>void}} SwitchAssist
 */

/** 现读一次改动再打开；读不到也照样打开，列表是空的（原版一样）。 @param {{workspace:string,branch:string,issue:any,refresh:()=>void}} options */
async function openSwitchAssist({ workspace, branch, issue, refresh }) {
  /** @type {any} */
  let status = null;
  try {
    status = await getJson(`/api/git/status?${query({ workspace })}`);
  } catch {
    // 照样打开
  }
  /** @type {SwitchAssist} */
  const assist = {
    workspace,
    branch,
    issue,
    refresh,
    current: status?.branch ?? null,
    files: status?.files || [],
    identity: typeof status?.identity_configured === "boolean" ? status.identity_configured : null,
  };
  openModal(t("git.branchSwitcher.blockedDialog.title"), () => html`<${SwitchBlocked} assist=${assist} />`);
}

/** 文件名在前，所在目录跟在后面淡一点，再是增删行数。 @param {{file:any}} props */
function SwitchFile({ file }) {
  const name = file.path.split("/").pop() || file.path;
  return html`<div class="switch-file" title=${file.path}>
    <span class="git-name">${name}</span>
    <span class="git-dir">${file.path.slice(0, -name.length)}</span>
    <span class="stats"><span class="add">+${file.added ?? 0}</span> <span class="del">-${file.removed ?? 0}</span></span>
  </div>`;
}

/** 第一步：哪些文件挡住了切换。 @param {{assist:SwitchAssist}} props */
function SwitchBlocked({ assist }) {
  const byPath = new Map(assist.files.map((file) => [file.path, file]));
  /** @type {string[]} */
  const paths = (assist.issue.paths || []).filter((/** @type {string} */ path) => path.trim());
  const untracked = assist.issue.code === "untracked-changes-would-be-overwritten";
  return html`<div class="push-dialog">
    <div class="dialog-text">${t(untracked ? "git.branchSwitcher.blockedDialog.description.untracked" : "git.branchSwitcher.blockedDialog.description.tracked")}</div>
    <div class="push-note"><${Icon} name="circle-alert" /><span>${t("git.branchSwitcher.blockedDialog.helper")}</span></div>
    <div class="push-card">
      <div class="push-row">
        <span class="push-label">${t("git.branchSwitcher.blockedDialog.filesLabel")}</span>
        <span class="push-value">${t("git.branchSwitcher.commitDialog.changesValue", { count: assist.files.length })}</span>
      </div>
      <div class="switch-files">
        ${paths.map((path) => html`<${SwitchFile} key=${path} file=${byPath.get(path) ?? { path }} />`)}
      </div>
    </div>
    <div class="confirm-actions">
      <button class="ghost-btn" onClick=${closeModal}>${t("common.cancel")}</button>
      <button
        class="confirm-btn"
        onClick=${() => openModal(t("git.branchSwitcher.commitDialog.title"), () => html`<${SwitchCommit} assist=${assist} />`)}
      >
        ${t("git.branchSwitcher.blockedDialog.submitAction")}
      </button>
    </div>
  </div>`;
}

/**
 * 第二步：暂存并提交全部改动，提交完自动接着切换（原版 commitAndSwitchBranch）。留空时用原版的提交信息模板。
 * 接着切换又被挡住时重新打开第一步；别的原因关掉对话框提示（原版留在这一步，再提交只会报没东西可提交）。
 * @param {{assist:SwitchAssist}} props
 */
function SwitchCommit({ assist }) {
  const [message, setMessage] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const added = assist.files.reduce((sum, file) => sum + (file.added || 0), 0);
  const removed = assist.files.reduce((sum, file) => sum + (file.removed || 0), 0);
  const noIdentity = assist.identity === false;
  const submit = async () => {
    if (busy || noIdentity) return;
    setBusy(true);
    setError("");
    const { workspace, branch, refresh } = assist;
    const paths = [...new Set([...assist.files.map((file) => file.path), ...(assist.issue.paths || [])])];
    const fallback = branch.trim() ? `chore: checkpoint before switching to ${branch.trim()}` : "chore: checkpoint before switching branches";
    try {
      if (paths.length) await sendJson("/api/git/stage", { workspace, paths });
      await sendJson("/api/git/commit", { workspace, message: message.trim() || fallback });
    } catch (failure) {
      setError(t("git.branchSwitcher.commitDialog.error.requestFailed", { error: /** @type {Error} */ (failure).message }));
      setBusy(false);
      return;
    }
    refresh();
    closeModal();
    await switchBranch({ workspace, branch, refresh });
  };
  return html`<form
    class="push-dialog"
    onSubmit=${(/** @type {Event} */ e) => {
      e.preventDefault();
      submit();
    }}
  >
    <div class="dialog-text">${t("git.branchSwitcher.commitDialog.description", { branchName: assist.branch })}</div>
    <div class="push-card">
      <div class="push-row">
        <span class="push-label">${t("git.branchSwitcher.commitDialog.currentBranchLabel")}</span>
        <span class="push-value strong"><${Icon} name="git-branch" />${assist.current || t("git.detached")}</span>
      </div>
      <div class="push-rows">
        <div class="push-row">
          <span class="push-label">${t("git.branchSwitcher.commitDialog.changesLabel")}</span>
          <span class="push-value">
            ${t("git.branchSwitcher.commitDialog.changesValue", { count: assist.files.length })}
            <span class="stats"><span class="add">+${added}</span> <span class="del">-${removed}</span></span>
          </span>
        </div>
      </div>
    </div>
    ${noIdentity ? html`<div class="push-note"><${Icon} name="circle-alert" /><span>${t("git.branchSwitcher.commitDialog.identityMissing")}</span></div>` : null}
    <label class="switch-message">
      <span class="push-label">${t("git.branchSwitcher.commitDialog.messageLabel")}</span>
      <textarea
        rows="5"
        value=${message}
        disabled=${busy}
        placeholder=${t("git.branchSwitcher.commitDialog.messagePlaceholder")}
        onInput=${(/** @type {any} */ e) => setMessage(e.currentTarget.value)}
        onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
          if (e.key !== "Enter" || !(e.metaKey || e.ctrlKey) || isComposing(e)) return;
          e.preventDefault();
          submit();
        }}
      ></textarea>
      <span class="switch-helper">${t("git.branchSwitcher.commitDialog.messageHelper")}</span>
    </label>
    ${error ? html`<div class="switch-error" role="alert">${error}</div>` : null}
    <div class="confirm-actions">
      <button type="button" class="ghost-btn" disabled=${busy} onClick=${closeModal}>${t("common.cancel")}</button>
      <button type="submit" class="confirm-btn" disabled=${busy || noIdentity}>
        ${busy ? html`<${Icon} name="loader" class="spin" />` : null}${t("git.branchSwitcher.commitDialog.confirm")}
      </button>
    </div>
  </form>`;
}

/** 分支列表：搜索、切换、新建。挂载时拉取分支；`onDone` 在选了一项或按 Esc 时调用。当前分支下面写着有几个文件没提交。
 * @param {{workspace:string,status:any,refresh:()=>void,onDone:()=>void}} props */
export function BranchList({ workspace, status, refresh, onDone }) {
  const [branches, setBranches] = useState(/** @type {any[]} */ ([]));
  const [q, setQ] = useState("");
  useEffect(() => {
    getJson(`/api/git/branches?${query({ workspace })}`).then(
      (data) => setBranches(data.branches || []),
      (error) => toast(t("git.branchSwitcher.error.requestFailed", { error: error.message }), "error"),
    );
  }, [workspace]);
  const checkout = (/** @type {string} */ branch, /** @type {boolean} */ create) => {
    onDone();
    switchBranch({ workspace, branch, create, refresh });
  };
  const needle = q.trim().toLowerCase();
  const filtered = branches.filter((b) => !needle || b.name.toLowerCase().includes(needle));
  const exact = branches.some((b) => b.name === q.trim());
  const dirty = status.files?.length || 0;
  return html`<input
      type="text"
      autofocus
      placeholder=${t("git.findBranch")}
      value=${q}
      onInput=${(/** @type {any} */ e) => setQ(e.currentTarget.value)}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (e.key === "Escape") onDone();
        if (e.key === "Enter" && !isComposing(e) && q.trim() && !exact) checkout(q.trim(), true);
      }}
    />
    <div class="branch-list">
      ${q.trim() && !exact
        ? html`<button onClick=${() => checkout(q.trim(), true)}><${Icon} name="plus" />${t("git.createBranch", { name: q.trim() })}</button>`
        : null}
      ${filtered.map(
        (branch) => html`<button key=${branch.name} class=${branch.current ? "active" : ""} onClick=${() => (branch.current ? onDone() : checkout(branch.name, false))}>
          <${Icon} name=${branch.current ? "check" : "git-branch"} />
          <span class="branch-name">
            <span>${branch.name}</span>
            ${branch.current && dirty ? html`<span class="branch-dirty">${t("git.branchSwitcher.currentDirty", { count: dirty })}</span>` : null}
          </span>
        </button>`,
      )}
    </div>`;
}

/** @param {{workspace:string,status:any,refresh:()=>void}} props */
function BranchSwitcher({ workspace, status, refresh }) {
  const [open, setOpen] = useState(false);
  return html`<div class="branch-wrap">
    <button class="branch-btn" aria-expanded=${open} onClick=${() => setOpen(!open)}>
      <${Icon} name="git-branch" /><span>${status.branch || t("git.detached")}</span><${Icon} name="chevron-down" class="chev" />
    </button>
    ${open
      ? html`<div class="branch-menu">
          <${BranchList} workspace=${workspace} status=${status} refresh=${refresh} onDone=${() => setOpen(false)} />
        </div>`
      : null}
  </div>`;
}

/** 文件变更范围的两种高亮，和时间线的分开：切换范围时互不清掉。 */
const FIND_NAMES = /** @type {const} */ (["nocode-find-diff", "nocode-find-diff-current"]);
/** 查找时最多拉多少个文件的 diff、同时拉几个。 */
const FIND_MAX_FILES = 200;
const FIND_CONCURRENCY = 4;

/** 查找用的 diff 文字：每行规范化，只算 DiffView 画出来的那些行。 @type {WeakMap<object,string>} */
const diffTexts = new WeakMap();

/** @param {any} data */
function diffText(data) {
  let text = diffTexts.get(data);
  if (text === undefined) {
    text = searchText(parseUnified(data.diff).slice(0, MAX_ROWS).map((row) => row.text));
    diffTexts.set(data, text);
  }
  return text;
}

/** @typedef {{file:number,path:string,n:number,key:string}} DiffMatch */

/**
 * 文件变更范围的任务内查找（原版 GitPane 的文件变更查找）：有查找词时把列表里的 diff 都拉下来数命中，
 * 跳到哪一处就展开那个文件、滚到它，再把那一处居中。
 * @param {{
 *   workspace:string,
 *   files:any[],
 *   source:string,
 *   cache:DiffCache,
 *   expanded:Set<string>,
 *   setExpanded:(update:(current:Set<string>)=>Set<string>)=>void,
 *   list:{current:import("../core/virtual.js").VirtualHandle|null},
 *   root:{current:HTMLElement|null},
 * }} options
 */
function useChangesFind({ workspace, files, source, cache, expanded, setExpanded, list, root }) {
  const active = findOpen.value && findScope.value === "changes";
  const needle = active ? normalizeQuery(findQuery.value) : "";
  const [loads, setLoads] = useState(0);
  // 拉失败的不再重试，也不算还在拉；缓存换掉（刷新、文件变了）时一起清
  const failed = useMemo(() => /** @type {Set<string>} */ (new Set()), [cache]);
  const targets = files.slice(0, FIND_MAX_FILES);
  /** @param {any} file */
  const keyOf = (file) => `${diffSource(file, source)}\0${file.path}`;
  const signature = targets.map(keyOf).join("\n");
  const settling = !!needle && targets.some((file) => !cache.map.has(keyOf(file)) && !failed.has(keyOf(file)));
  // 并发拉还没拉过的 diff，进展开时用的同一个缓存
  useEffect(() => {
    if (!needle) return;
    let live = true;
    let running = 0;
    const queue = targets.filter((file) => !cache.map.has(keyOf(file)) && !failed.has(keyOf(file)));
    const pump = () => {
      while (live && running < FIND_CONCURRENCY && queue.length) {
        const file = queue.shift();
        const key = keyOf(file);
        running++;
        getJson(`/api/git/diff?${query({ workspace, path: file.path, source: diffSource(file, source) })}`)
          .then(
            (data) => cache.map.set(key, data),
            () => failed.add(key),
          )
          .finally(() => {
            running--;
            if (!live) return;
            setLoads((n) => n + 1);
            pump();
          });
      }
    };
    pump();
    return () => {
      live = false;
    };
  }, [!!needle, cache, signature, workspace]);

  const matches = useMemo(() => {
    /** @type {DiffMatch[]} */
    const out = [];
    if (!needle) return out;
    targets.forEach((file, index) => {
      const data = cache.map.get(keyOf(file));
      if (!data?.diff) return;
      const text = diffText(data);
      let n = 0;
      for (let at = text.indexOf(needle); at >= 0; at = text.indexOf(needle, at + needle.length)) {
        out.push({ file: index, path: file.path, n, key: `${file.path}:${n}` });
        n++;
      }
    });
    return out;
  }, [needle, loads, cache, signature]);

  /** @param {DiffMatch|null} current */
  const paint = (current) => {
    const pane = root.current;
    if (!pane) return null;
    const byPath = groupBy(matches, (match) => match.path);
    /** @type {[DiffMatch[],Element][]} */
    const mounted = [];
    for (const row of pane.querySelectorAll(".git-file[data-path]")) {
      const group = byPath.get(/** @type {HTMLElement} */ (row).dataset.path || "");
      const card = group ? row.querySelector(".diff-card") : null;
      if (group && card) mounted.push([group, card]);
    }
    return paintMatches(mounted, needle, current, FIND_NAMES);
  };
  useFindScope({
    active,
    needle,
    matches,
    root,
    names: FIND_NAMES,
    // 切到这个范围时面板才打开：diff 拉到、第一处命中出来就跳过去
    jumpOnMount: true,
    settling,
    paint,
    jump(goal, alive) {
      if (!expanded.has(goal.path)) setExpanded((current) => new Set(current).add(goal.path));
      let tries = 0;
      const step = () => {
        if (!alive()) return;
        const card = root.current?.querySelector(`.git-file[data-path="${CSS.escape(goal.path)}"] .diff-card`);
        const box = card?.closest(".vlist");
        if (!card || !box) {
          if (tries % 3 === 0) list.current?.scrollToIndex(goal.file, "start");
          if (++tries < 40) setTimeout(step, 16);
          return;
        }
        centerIn(box, paint(goal) || card);
      };
      step();
    },
  });
}

export function GitPane() {
  const workspace = activeWorkspace.value;
  const [status, setStatus] = useState(/** @type {any} */ (null));
  const [error, setError] = useState(/** @type {string|null} */ (null));
  const [source, setSource] = useState("unstaged");
  const [find, setFind] = useState("");
  const [tick, setTick] = useState(0);
  const [expanded, setExpanded] = useState(/** @type {Set<string>} */ (new Set()));
  const [compare, setCompare] = useState(/** @type {{workspace:string,data?:any,error?:string}|null} */ (null));
  const refresh = () => setTick((n) => n + 1);
  const revision = fsRevision.value;
  useEffect(() => {
    let live = true;
    getJson(`/api/git/status?${query({ workspace })}`).then(
      (data) => {
        if (!live) return;
        setStatus(data);
        setError(null);
      },
      (failure) => live && setError(failure.message),
    );
    return () => {
      live = false;
    };
  }, [workspace, tick, revision]);
  // 「分支」来源选中时才拉，跟着状态一起刷新
  const branch = source === "branch";
  useEffect(() => {
    if (!branch) return;
    let live = true;
    getJson(`/api/git/compare?${query({ workspace })}`).then(
      (data) => live && setCompare({ workspace, data }),
      (failure) => live && setCompare({ workspace, error: failure.message }),
    );
    return () => {
      live = false;
    };
  }, [workspace, tick, revision, branch]);
  const cache = useMemo(() => /** @type {DiffCache} */ ({ map: new Map() }), [workspace, tick, revision]);
  const root = useRef(/** @type {HTMLDivElement|null} */ (null));
  const list = useRef(/** @type {import("../core/virtual.js").VirtualHandle|null} */ (null));

  const lastTurn = source === "turn";
  const view = activeView.value;
  const turnFiles = lastTurn && view ? lastTurnFiles(view) : [];
  const branchState = branch && compare?.workspace === workspace ? compare : null;
  const files = !status?.is_repo ? [] : lastTurn ? turnFiles : branch ? branchState?.data?.files || [] : filesFor(status, source);
  const needle = find.trim().toLowerCase();
  const shown = needle ? files.filter((/** @type {any} */ f) => f.path.toLowerCase().includes(needle)) : files;
  const rowSource = lastTurn ? "unstaged" : source;
  useChangesFind({ workspace, files: shown, source: rowSource, cache, expanded, setExpanded, list, root });

  if (error) return html`<div class="pane-hint error">${error}</div>`;
  if (!status) return html`<div class="pane-hint">${t("common.loading")}</div>`;
  if (!status.is_repo) return html`<div class="pane-hint">${t("git.notRepo")}</div>`;

  const toggle = (/** @type {string} */ path) =>
    setExpanded((current) => {
      const next = new Set(current);
      if (!next.delete(path)) next.add(path);
      return next;
    });
  return html`<div class="git-pane" ref=${root}>
    <div class="git-toolbar">
      <${BranchSwitcher} workspace=${workspace} status=${status} refresh=${refresh} />
      ${status.ahead || status.behind ? html`<span class="git-sync">↑${status.ahead} ↓${status.behind}</span>` : null}
      <span class="spacer"></span>
      <button class="icon-btn" title=${t("git.refresh")} aria-label=${t("git.refresh")} onClick=${refresh}><${Icon} name="refresh-cw" /></button>
    </div>
    <div class="seg small git-sources" role="tablist">
      ${["unstaged", "staged", "branch", "turn"].map(
        (name) => html`<button role="tab" aria-selected=${source === name} class=${source === name ? "active" : ""} onClick=${() => setSource(name)}>
          ${t(`git.source.${name}`)}
        </button>`,
      )}
    </div>
    ${branchState?.data?.base ? html`<div class="git-base">${t("git.branchBase", { base: branchState.data.base })}</div>` : null}
    <input class="git-find" type="text" placeholder=${t("git.find")} value=${find} onInput=${(/** @type {any} */ e) => setFind(e.currentTarget.value)} />
    ${branch && !branchState
      ? html`<div class="git-files"><div class="pane-hint">${t("common.loading")}</div></div>`
      : branchState?.error
        ? html`<div class="git-files"><div class="pane-hint error">${branchState.error}</div></div>`
        : shown.length
          ? html`<${VirtualList}
              class="git-files"
              items=${shown}
              keyOf=${(/** @type {any} */ file) => file.path}
              sizeKeyOf=${(/** @type {any} */ file) => (expanded.has(file.path) ? `${rowSource}\0${file.path}` : "row")}
              estimate=${ROW_HEIGHT}
              handle=${list}
              render=${(/** @type {any} */ file) => html`<${FileRow}
                workspace=${workspace}
                file=${file}
                source=${rowSource}
                refresh=${refresh}
                open=${expanded.has(file.path)}
                onToggle=${() => toggle(file.path)}
                cache=${cache}
              />`}
            />`
          : html`<div class="git-files"><div class="pane-hint">${t("git.clean")}</div></div>`}
    <${CommitBox} workspace=${workspace} status=${status} refresh=${refresh} />
  </div>`;
}

/** @param {import("../chat/model.js").SessionView} view */
function lastTurnFiles(view) {
  const items = view.items.value;
  let start = items.length - 1;
  while (start >= 0 && !(items[start].kind === "user")) start--;
  return changedFiles(items.slice(Math.max(start, 0))).map((file) => ({
    path: relativeTo(view.workspace.value, file.path),
    added: file.added,
    removed: file.removed,
    kind: "modified",
  }));
}

/**
 * 工作区内的绝对路径转成相对路径（服务端只收相对路径，命令面板也用它显示）。Windows 工作区（盘符、
 * `\\?\`、UNC）不分大小写，`\` 与 `/` 等价，结果统一用 `/`——git 两种都认。
 * @param {string} root @param {string} path
 */
export function relativeTo(root, path) {
  if (!/^(?:[a-z]:[\\/]|\\\\)/i.test(root)) {
    const prefix = root.endsWith("/") ? root : `${root}/`;
    return path.startsWith(prefix) ? path.slice(prefix.length) : path;
  }
  const normalize = (/** @type {string} */ value) =>
    value
      .replace(/^\\\\\?\\UNC\\/i, "\\\\")
      .replace(/^\\\\\?\\/, "")
      .replace(/\\/g, "/");
  const base = normalize(root).replace(/\/+$/, "");
  const target = normalize(path);
  return target.toLowerCase().startsWith(`${base.toLowerCase()}/`) ? target.slice(base.length + 1) : path;
}


