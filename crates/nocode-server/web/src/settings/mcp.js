// @ts-check
// MCP 服务器设置（原版 McpSettingsSection、McpServerList、McpServerForm）。
// 用户级写 ~/.nocode/cli/config.json 的 mcp.servers，项目级写 <项目>/.nocode/config.json；
// 项目文件没声明 server 时列出 .agents/mcp.json 的条目，这些只能开关。
// 连接状态来自运行时：项目级看该项目，用户级看当前工作区。「⋯ → 导入」从外部 Agent 导入（agentImport.js）。
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { getJson, query, sendJson } from "../core/api.js";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { locale, t } from "../core/i18n.js";
import { activeWorkspace, conversationWorkspace, projects } from "../core/store.js";
import { confirmDialog, toast } from "../core/ui.js";
import { AgentImportDialog } from "./agentImport.js";
import { EmptyCard, Modal, MoreActions, Placeholder, RefreshButton, ScopeMenu, SearchInput, Switch, USER_SCOPE, visiblePane, workspaceOptions } from "./parts.js";

/** @typedef {{name:string,config:Record<string,any>,enabled:boolean,source:"nocode"|"agents",filePath:string}} FileServer */
/** @typedef {{declarationDigest:string,sourcePaths:string[],display:string,trusted:boolean}} TrustReview */
/** @typedef {{status:string,toolCount?:number,error?:string,failureKind?:string,authorization?:{authorizationUrl?:string},workspaceTrust?:TrustReview}} RuntimeStatus */
/** 展示态：disabled | connected | connecting | error | disconnected | untrusted | unknown。 */
/** @typedef {{server:FileServer,runtime?:RuntimeStatus,state:string}} Row */
/** @typedef {{name:string,type:string,command:string,args:string,env:string,url:string,headers:string,timeoutMs:string,oauth:string,protocolVersion:string,extra:Record<string,any>}} FormState */

const PANE = "mcp";
const POLL_MS = 1000;
/** 连接中 / 等授权时轮询状态，最多这么久。 */
const POLL_LIMIT_MS = 5 * 60_000;
const PROTOCOL_VERSIONS = ["legacy", "auto", "2026-07-28"];
/** 原版表单不管、但配置里合法的字段：编辑保存时原样带回，不能丢。 */
const EXTRA_KEYS = ["cwd", "alwaysLoad", "isolation"];
const FAILURE_KINDS = new Set([
  "config_invalid",
  "runtime_unavailable",
  "process_start_failed",
  "network_unreachable",
  "connection_timeout",
  "protocol_negotiation_failed",
  "tool_list_failed",
  "unexpected_disconnect",
  "oauth_authorization_failed",
  "official_origin_untrusted",
  "server_not_found",
  "server_unavailable",
  "rate_limited",
  "server_internal_error",
  "protocol_error",
  "status_unavailable",
  "connection_failed",
]);
const JSON_PLACEHOLDER = '{\n  "my-mcp-server": {\n    "type": "http",\n    "url": "https://example.com/mcp"\n  }\n}';

/** @type {FormState} */
const EMPTY_FORM = { name: "", type: "stdio", command: "", args: "", env: "", url: "", headers: "", timeoutMs: "", oauth: "", protocolVersion: "", extra: {} };

/** @param {unknown} value @returns {value is Record<string, any>} */
function isRecord(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** @param {Record<string, any>} cfg */
function configType(cfg) {
  if (cfg.type === "sse") return "sse";
  if (cfg.type === "streamableHttp") return "streamableHttp";
  if (cfg.command) return "stdio";
  return "http";
}

/** 原版 serverToForm / jsonDraftToForm 的共同部分。 @param {string} name @param {Record<string, any>} cfg @returns {FormState} */
function configToForm(name, cfg) {
  /** @type {Record<string, any>} */
  const extra = {};
  for (const key of EXTRA_KEYS) if (cfg[key] !== undefined) extra[key] = cfg[key];
  return {
    name,
    type: configType(cfg),
    command: typeof cfg.command === "string" ? cfg.command : "",
    args: Array.isArray(cfg.args) ? cfg.args.join(" ") : "",
    env: cfg.env ? JSON.stringify(cfg.env, null, 2) : "",
    url: typeof cfg.url === "string" ? cfg.url : "",
    headers: cfg.headers ? JSON.stringify(cfg.headers, null, 2) : "",
    timeoutMs: typeof cfg.timeoutMs === "number" ? String(cfg.timeoutMs) : "",
    oauth: isRecord(cfg.oauth) ? JSON.stringify(cfg.oauth, null, 2) : "",
    // 不认识的取值归一为未设置（等价 auto）
    protocolVersion: PROTOCOL_VERSIONS.includes(cfg.protocolVersion) ? cfg.protocolVersion : "",
    extra,
  };
}

/** @param {string} text */
function parseJson(text) {
  if (!text.trim()) return undefined;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

/** @param {string} value */
function parseTimeoutMs(value) {
  const trimmed = value.trim();
  if (!trimmed) return undefined;
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) && parsed > 0 ? Math.floor(parsed) : undefined;
}

/** 原版 formToConfig。 @param {FormState} form */
function formToConfig(form) {
  const timeoutMs = parseTimeoutMs(form.timeoutMs);
  const common = {
    ...(timeoutMs !== undefined ? { timeoutMs } : {}),
    ...(form.protocolVersion ? { protocolVersion: form.protocolVersion } : {}),
  };
  if (form.type === "stdio") {
    const env = parseJson(form.env);
    return {
      type: "stdio",
      command: form.command,
      args: form.args.trim() ? form.args.trim().split(/\s+/) : [],
      ...(env !== undefined ? { env } : {}),
      ...common,
      ...form.extra,
    };
  }
  const headers = parseJson(form.headers);
  const oauth = parseJson(form.oauth);
  // cwd 只属于 stdio
  const { cwd: _cwd, ...extra } = form.extra;
  return {
    type: form.type,
    url: form.url,
    ...(headers !== undefined ? { headers } : {}),
    ...(oauth !== undefined ? { oauth } : {}),
    ...common,
    ...extra,
  };
}

/** @param {FormState} form */
function formToJsonDraft(form) {
  return JSON.stringify({ [form.name.trim() || "my-mcp-server"]: formToConfig(form) }, null, 2);
}

/**
 * 原版 jsonDraftToForm：认 `{"mcpServers": {...}}`、单个 `{"名字": {...}}` 和裸配置。
 * @param {string} text @param {FormState} fallback @returns {FormState}
 */
function jsonDraftToForm(text, fallback) {
  const parsed = JSON.parse(text);
  let name = fallback.name.trim();
  let config = parsed;
  if (isRecord(parsed) && isRecord(parsed.mcpServers)) {
    const entries = Object.entries(parsed.mcpServers).filter(([, value]) => isRecord(value));
    if (entries.length !== 1) throw new Error(t("mcp.form.jsonMultiple"));
    [name, config] = entries[0];
  } else if (isRecord(parsed)) {
    const entries = Object.entries(parsed).filter(([, value]) => isRecord(value));
    if (entries.length === 1 && !("type" in parsed) && !("command" in parsed) && !("url" in parsed)) {
      [name, config] = entries[0];
    }
  }
  if (!isRecord(config)) throw new Error(t("mcp.form.jsonInvalid"));
  if (!name) throw new Error(t("mcp.form.jsonNameRequired"));
  return configToForm(name, config);
}

/** @param {unknown} failure */
function jsonMessage(failure) {
  if (failure instanceof SyntaxError) return `${t("mcp.form.jsonParseError")}: ${failure.message}`;
  return failure instanceof Error && failure.message ? failure.message : t("mcp.form.jsonParseError");
}

/** @param {string} scope */
function workspaceParam(scope) {
  return scope === USER_SCOPE ? undefined : scope;
}

/** 用户级 server 的连接状态看当前工作区（运行时按工作区连接）。 @param {string} scope */
function statusWorkspace(scope) {
  if (scope !== USER_SCOPE) return scope;
  return activeWorkspace.peek() || projects.peek()[0]?.path || conversationWorkspace.peek() || "";
}

/** 默认选当前项目，没有项目时选用户级（原版 resolveDefaultSettingsScopeKey）。 */
function defaultScope() {
  const current = activeWorkspace.peek();
  return projects.peek().some((project) => project.path === current) ? current : USER_SCOPE;
}

/** @param {FileServer} server @param {RuntimeStatus|undefined} runtime @param {string|undefined} local @param {boolean} pending */
function displayState(server, runtime, local, pending) {
  if (!server.enabled) return "disabled";
  if (local) return local;
  if (!runtime) return pending ? "connecting" : "unknown";
  if (runtime.status === "failed") return "error";
  // 配置刚打开、运行时还停在旧状态
  if (runtime.status === "disabled") return "unknown";
  return runtime.status;
}

/** @param {Row} row */
function needsAttention(row) {
  return Boolean(row.runtime?.authorization?.authorizationUrl) || row.state === "error";
}

/** @param {string|undefined} kind */
function failureKey(kind) {
  return `mcp.failure.${kind && FAILURE_KINDS.has(kind) ? kind : "connection_failed"}`;
}

/** @param {string} state @param {string|undefined} failureKind */
function statusReason(state, failureKind) {
  switch (state) {
    case "untrusted":
      return t("mcp.trust.pending");
    case "error":
      return t(failureKey(failureKind));
    case "connected":
      return t("mcp.status.connectedReason");
    case "connecting":
      return t("mcp.status.connectingReason");
    case "disconnected":
      return t("mcp.status.disconnectedReason");
    default:
      return t("mcp.status.unknownReason");
  }
}

/** @param {Record<string, any>} body */
function change(body) {
  return sendJson("/api/capabilities/mcp", body);
}

export function McpSettings() {
  void locale.value;
  const visible = visiblePane.value === PANE;
  const options = workspaceOptions(projects.value);
  const [scope, setScope] = useState(defaultScope);
  const scopeRef = useRef(scope);
  scopeRef.current = scope;
  const [list, setList] = useState(/** @type {FileServer[]|null} */ (null));
  const [listError, setListError] = useState("");
  const [statuses, setStatuses] = useState(/** @type {Record<string, RuntimeStatus>} */ ({}));
  const [pending, setPending] = useState(false);
  const [local, setLocal] = useState(/** @type {Record<string, string>} */ ({}));
  const [refreshing, setRefreshing] = useState(false);
  const [search, setSearch] = useState("");
  const [editor, setEditor] = useState(/** @type {{server?:FileServer,scope:string}|null} */ (null));
  const [trustRow, setTrustRow] = useState(/** @type {Row|null} */ (null));
  const [importing, setImporting] = useState(false);
  const listSeq = useRef(0);
  const statusSeq = useRef(0);
  const pollTimer = useRef(/** @type {ReturnType<typeof setTimeout>|undefined} */ (undefined));
  const pollSince = useRef(0);

  const loadList = async () => {
    const id = ++listSeq.current;
    try {
      const data = await getJson(`/api/capabilities/mcp?${query({ workspace: workspaceParam(scopeRef.current) })}`);
      if (id !== listSeq.current) return;
      setList(data.servers || []);
      setListError("");
    } catch (failure) {
      if (id !== listSeq.current) return;
      setList([]);
      setListError(/** @type {Error} */ (failure).message);
    }
  };

  /** @param {boolean} [refresh] 让运行时重读配置并重连（刷新按钮、信任之后）。 */
  const loadStatus = async (refresh = false) => {
    clearTimeout(pollTimer.current);
    const id = ++statusSeq.current;
    const workspace = statusWorkspace(scopeRef.current);
    if (!workspace) {
      setStatuses({});
      setPending(false);
      setLocal({});
      return;
    }
    try {
      const data = await getJson(`/api/capabilities/mcp/status?${query({ workspace, refresh: refresh ? 1 : undefined })}`);
      if (id !== statusSeq.current) return;
      /** @type {Record<string, RuntimeStatus>} */
      const servers = data.servers || {};
      setStatuses(servers);
      setPending(!!data.pending);
      setLocal({});
      const busy =
        data.pending || Object.values(servers).some((status) => status.status === "connecting" || status.authorization?.authorizationUrl);
      if (busy && visiblePane.peek() === PANE && Date.now() - pollSince.current < POLL_LIMIT_MS) {
        pollTimer.current = setTimeout(() => loadStatus(), POLL_MS);
      }
    } catch (failure) {
      if (id !== statusSeq.current) return;
      setStatuses({});
      setPending(false);
      setLocal({});
      if (refresh) toast(t("mcp.refreshFailed", { error: /** @type {Error} */ (failure).message }), "error");
    }
  };

  const reload = (refresh = false) => {
    pollSince.current = Date.now();
    return Promise.all([loadList(), loadStatus(refresh)]);
  };

  // 选中的项目被移除了：回到用户级
  useEffect(() => {
    if (scope !== USER_SCOPE && !projects.value.some((project) => project.path === scope)) setScope(USER_SCOPE);
  }, [projects.value, scope]);

  // 分区显示出来（每次打开设置、切到本分区）和切作用域时重新读
  useEffect(() => {
    if (!visible) {
      clearTimeout(pollTimer.current);
      return;
    }
    setList(null);
    setStatuses({});
    setPending(false);
    setLocal({});
    setImporting(false);
    reload();
  }, [visible, scope]);

  // 去浏览器授权回来时立刻看一眼状态
  useEffect(() => {
    const onFocus = () => {
      if (visiblePane.peek() !== PANE) return;
      pollSince.current = Date.now();
      loadStatus();
    };
    window.addEventListener("focus", onFocus);
    return () => {
      window.removeEventListener("focus", onFocus);
      clearTimeout(pollTimer.current);
    };
  }, []);

  const query_ = search.trim().toLocaleLowerCase();
  const rows = useMemo(
    () =>
      (list || [])
        .filter(
          (server) =>
            !query_ ||
            [server.name, server.config.url, server.config.command].some(
              (value) => typeof value === "string" && value.toLocaleLowerCase().includes(query_),
            ),
        )
        .map((server, index) => {
          const runtime = statuses[server.name];
          return { index, row: { server, runtime, state: displayState(server, runtime, local[server.name], pending) } };
        })
        // 等授权、连不上的置顶，其余保持文件里的顺序
        .sort((a, b) => Number(needsAttention(b.row)) - Number(needsAttention(a.row)) || a.index - b.index)
        .map((entry) => entry.row),
    [list, statuses, local, pending, query_],
  );

  /** @param {FileServer} server @param {boolean} enabled */
  const toggle = async (server, enabled) => {
    setList((current) => current?.map((item) => (item.name === server.name && item.source === server.source ? { ...item, enabled } : item)) ?? current);
    setLocal((current) => ({ ...current, [server.name]: enabled ? "connecting" : "unknown" }));
    try {
      await change({ action: "set-enabled", name: server.name, workspace: workspaceParam(scope), enabled, source: server.source });
    } catch (failure) {
      toast(/** @type {Error} */ (failure).message, "error");
    }
    reload();
  };

  /** @param {FormState} form @param {string} target @param {FileServer|undefined} initial */
  const save = async (form, target, initial) => {
    const config = { ...formToConfig(form), ...(initial && !initial.enabled ? { enabled: false } : {}) };
    try {
      await change({ action: "upsert", name: initial ? initial.name : form.name.trim(), workspace: workspaceParam(target), config });
    } catch (failure) {
      toast(/** @type {Error} */ (failure).message, "error");
      return;
    }
    setEditor(null);
    // 存到了别的作用域：列表跟过去，免得看着像没保存
    if (target !== scope) setScope(target);
    else reload();
  };

  /** @param {FileServer} server @param {string} target */
  const remove = async (server, target) => {
    const ok = await confirmDialog(t("mcp.delete.title", { name: server.name }), t("mcp.delete.description"), {
      ok: t("mcp.delete.action"),
      danger: true,
    });
    if (!ok) return;
    try {
      await change({ action: "delete", name: server.name, workspace: workspaceParam(target) });
    } catch (failure) {
      toast(/** @type {Error} */ (failure).message, "error");
      return;
    }
    setEditor(null);
    reload();
  };

  const decideTrust = async () => {
    const row = trustRow;
    const review = row?.runtime?.workspaceTrust;
    setTrustRow(null);
    if (!row || !review) return;
    try {
      await sendJson("/api/capabilities/mcp/trust", {
        workspace: scope,
        name: row.server.name,
        digest: review.declarationDigest,
        trusted: !review.trusted,
      });
    } catch {
      toast(t("mcp.trust.failed"), "error");
      return;
    }
    pollSince.current = Date.now();
    loadStatus(true);
  };

  const refresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await reload(true);
    } finally {
      setRefreshing(false);
    }
  };

  const create = () => setEditor({ scope });

  if (editor) {
    return html`<${McpForm}
      initial=${editor.server}
      scope=${editor.scope}
      options=${options}
      onScopeChange=${(/** @type {string} */ key) => setEditor({ ...editor, scope: key })}
      onSave=${(/** @type {FormState} */ form) => save(form, editor.scope, editor.server)}
      onDelete=${editor.server ? () => editor.server && remove(editor.server, editor.scope) : undefined}
      onCancel=${() => setEditor(null)}
    />`;
  }

  const workspaceScope = scope !== USER_SCOPE;
  return html`<div class="st-resource">
    <div class="st-toolbar">
      <div class="st-toolbar-start">
        <${ScopeMenu} value=${scope} options=${options} onChange=${setScope} />
        <span class="st-divider" aria-hidden="true"></span>
        <span class="st-tab-count">${t("mcp.title")}<span class="st-count">${rows.length}</span></span>
      </div>
      <${SearchInput} value=${search} placeholder=${t("mcp.searchPlaceholder")} onInput=${setSearch} />
    </div>
    ${listError ? html`<div class="st-alert">${listError}</div>` : null}
    ${list === null
      ? html`<${Placeholder}>${t("common.loading")}<//>`
      : query_ && rows.length === 0
        ? html`<div class="st-search-empty">${t("mcp.searchEmpty")}</div>`
        : html`<section class="st-group">
            <div class="st-list-head">
              <div class="st-group-title">
                <h3>${t("mcp.installed")}</h3>
                <span class="st-count">${t("mcp.itemCount", { count: rows.length })}</span>
              </div>
              <div class="st-list-head-actions">
                <${MoreActions} items=${[{ label: t("settings.import"), icon: "import", run: () => setImporting(true) }]} />
                <${RefreshButton} label=${t("mcp.refresh")} busy=${refreshing} onClick=${refresh} />
                <button class="confirm-btn small st-btn-icon" onClick=${create}><${Icon} name="plus" />${t("mcp.new")}</button>
              </div>
            </div>
            ${rows.length
              ? html`<div class="st-list">
                  ${rows.map(
                    (row) => html`<${ServerRow}
                      key=${row.server.source + ":" + row.server.name}
                      row=${row}
                      workspaceScope=${workspaceScope}
                      onEdit=${(/** @type {FileServer} */ server) => setEditor({ server, scope })}
                      onToggle=${toggle}
                      onTrust=${setTrustRow}
                    />`,
                  )}
                </div>`
              : html`<${EmptyCard} title=${t("mcp.emptyInstalledTitle")} description=${t("mcp.emptyInstalledDescription")}>
                  <button class="confirm-btn st-btn-icon" onClick=${create}><${Icon} name="plus" />${t("mcp.newServer")}</button>
                  <button class="ghost-btn st-btn-icon" onClick=${() => setImporting(true)}><${Icon} name="import" />${t("mcp.import.action")}</button>
                <//>`}
          </section>`}
    ${trustRow ? html`<${TrustDialog} row=${trustRow} onClose=${() => setTrustRow(null)} onConfirm=${decideTrust} />` : null}
    ${importing
      ? html`<${AgentImportDialog} category="mcpServers" workspace=${statusWorkspace(scope)} onClose=${() => setImporting(false)} onImported=${() => reload()} />`
      : null}
  </div>`;
}

/** @param {{state:string,reason:string}} props */
function StatusDot({ state, reason }) {
  const tone = { connected: "ok", connecting: "busy", error: "bad", untrusted: "warn" }[state] ?? "idle";
  return html`<span class=${"mcp-dot " + tone} title=${reason} role="img" aria-label=${reason}>
    ${state === "connecting" ? html`<${Icon} name="loader" />` : null}
  </span>`;
}

/** 失败原因 + 「详情」浮层（原始错误文本，可选中复制）。 @param {{kind?:string,error?:string}} props */
function Failure({ kind, error }) {
  const [anchor, setAnchor] = useState(/** @type {DOMRect|null} */ (null));
  const ref = useRef(/** @type {HTMLSpanElement|null} */ (null));
  useEffect(() => {
    if (!anchor) return;
    const inside = (/** @type {Event} */ e) => !!ref.current?.contains(/** @type {Node} */ (e.target));
    const onDown = (/** @type {MouseEvent} */ e) => !inside(e) && setAnchor(null);
    const onKey = (/** @type {KeyboardEvent} */ e) => e.key === "Escape" && setAnchor(null);
    const onScroll = (/** @type {Event} */ e) => !inside(e) && setAnchor(null);
    document.addEventListener("mousedown", onDown, true);
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("scroll", onScroll, true);
    window.addEventListener("resize", onScroll);
    return () => {
      document.removeEventListener("mousedown", onDown, true);
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("scroll", onScroll, true);
      window.removeEventListener("resize", onScroll);
    };
  }, [anchor]);
  const label = t("mcp.failure.technicalDetails");
  return html`<span class="mcp-failure">
    <span>${t(failureKey(kind))}</span>
    ${error
      ? html`<span class="mcp-details" ref=${ref} onClick=${(/** @type {MouseEvent} */ e) => e.stopPropagation()}>
          <button
            class="icon-btn mcp-details-btn"
            aria-label=${label}
            title=${label}
            aria-expanded=${!!anchor}
            onClick=${(/** @type {MouseEvent} */ e) =>
              setAnchor(anchor ? null : /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect())}
          >
            <${Icon} name="info" />
          </button>
          ${anchor
            ? html`<div
                class="mcp-popover"
                role="dialog"
                aria-label=${label}
                style=${{ left: `${Math.max(8, Math.min(anchor.left, innerWidth - 328))}px`, bottom: `${innerHeight - anchor.top + 6}px` }}
              >
                <div class="mcp-popover-title">${label}</div>
                <div class="mcp-popover-body">${error}</div>
              </div>`
            : null}
        </span>`
      : null}
  </span>`;
}

/**
 * 列表行（原版 McpServerItem，设置页不显示作用域徽标和工具数）。
 * @param {{row:Row,workspaceScope:boolean,onEdit:(server:FileServer)=>void,onToggle:(server:FileServer,enabled:boolean)=>void,onTrust:(row:Row)=>void}} props
 */
function ServerRow({ row, workspaceScope, onEdit, onToggle, onTrust }) {
  const { server, runtime, state } = row;
  const cfg = server.config;
  const typeLabel = cfg.command ? "stdio" : (cfg.type ?? (cfg.url ? "http" : "?"));
  // 工作区声明可能把凭据写进参数或 URL：列表只给类型，完整内容在信任确认里看（已脱敏）
  const description = workspaceScope
    ? typeLabel
    : cfg.url
      ? `${typeLabel} · ${cfg.url}`
      : cfg.command
        ? `${typeLabel} · ${cfg.command} ${(Array.isArray(cfg.args) ? cfg.args : []).join(" ")}`
        : typeLabel;
  const canEdit = server.source === "nocode";
  const review = runtime?.workspaceTrust;
  const authorizationUrl = runtime?.authorization?.authorizationUrl;
  const reason = statusReason(state, runtime?.failureKind);
  const openAuthorization = t("mcp.oauth.openAuthorization");
  return html`<div
    class=${"st-list-row mcp-row" + (canEdit ? " clickable" : "")}
    role=${canEdit ? "button" : undefined}
    tabindex=${canEdit ? 0 : undefined}
    data-mcp-status=${state}
    onClick=${canEdit ? () => onEdit(server) : undefined}
    onKeyDown=${canEdit
      ? (/** @type {KeyboardEvent} */ e) => {
          if (e.target !== e.currentTarget || (e.key !== "Enter" && e.key !== " ")) return;
          e.preventDefault();
          onEdit(server);
        }
      : undefined}
  >
    <span class="st-list-icon mcp-icon">
      <${Icon} name="cable" />
      <span class="mcp-dot-wrap"><${StatusDot} state=${state} reason=${reason} /></span>
    </span>
    <span class="st-list-text">
      <span class="st-list-name">${server.name}</span>
      <span class="st-list-sub">${description}</span>
      ${workspaceScope && (review || state === "untrusted")
        ? html`<span class="st-list-sub">${t(review?.trusted ? "mcp.trust.trusted" : "mcp.trust.pending")}</span>`
        : null}
      ${state === "error" ? html`<${Failure} kind=${runtime?.failureKind} error=${runtime?.error} />` : null}
    </span>
    <span class="st-list-actions" onClick=${(/** @type {MouseEvent} */ e) => e.stopPropagation()}>
      ${workspaceScope
        ? html`<button class="ghost-btn small" disabled=${!review} onClick=${() => onTrust(row)}>
            ${t(review?.trusted ? "mcp.trust.revoke" : "mcp.trust.action")}
          </button>`
        : null}
      ${authorizationUrl
        ? html`<button
            class="mcp-auth-link"
            aria-label=${openAuthorization}
            title=${openAuthorization}
            onClick=${() => window.open(authorizationUrl, "_blank", "noopener,noreferrer")}
          >
            <${Icon} name="external-link" /><span>${openAuthorization}</span>
          </button>`
        : null}
      <${Switch} checked=${server.enabled} label=${server.name} onChange=${(/** @type {boolean} */ next) => onToggle(server, next)} />
    </span>
  </div>`;
}

/** 信任 / 撤销信任确认：说明、声明来源文件、脱敏后的声明内容。 @param {{row:Row,onClose:()=>void,onConfirm:()=>void}} props */
function TrustDialog({ row, onClose, onConfirm }) {
  const review = row.runtime?.workspaceTrust;
  if (!review) return null;
  const trusting = !review.trusted;
  const name = row.server.name;
  return html`<${Modal}
    title=${t(trusting ? "mcp.trust.title" : "mcp.trust.revokeTitle", { name })}
    wide
    onClose=${onClose}
    footer=${html`<button class="ghost-btn" onClick=${onClose}>${t("common.cancel")}</button>
      <button class="confirm-btn" onClick=${onConfirm}>${t(trusting ? "mcp.trust.action" : "mcp.trust.revoke")}</button>`}
  >
    <div class="dialog-text">${[t("mcp.trust.description"), ...(review.sourcePaths || [])].join("\n\n")}</div>
    <pre class="st-code-block">${review.display}</pre>
  <//>`;
}

/** @param {{label:string,narrow?:boolean,children:any}} props */
function Field({ label, narrow, children }) {
  return html`<div class=${"auto-field" + (narrow ? " st-form-narrow" : "")}>
    <span class="auto-field-label">${label}</span>
    ${children}
  </div>`;
}

/** @param {Event} e */
function valueOf(e) {
  return /** @type {HTMLInputElement} */ (e.currentTarget).value;
}

/**
 * 新建 / 编辑（原版 McpServerForm）：表单与 JSON 两种写法，作用域只在新建时可改。
 * @param {{initial?:FileServer,scope:string,options:{key:string,label:string}[],onScopeChange:(key:string)=>void,onSave:(form:FormState)=>Promise<void>,onDelete?:()=>void,onCancel:()=>void}} props
 */
function McpForm({ initial, scope, options, onScopeChange, onSave, onDelete, onCancel }) {
  const [mode, setMode] = useState(/** @type {"form"|"json"} */ ("form"));
  const [form, setForm] = useState(() => (initial ? configToForm(initial.name, initial.config) : { ...EMPTY_FORM, extra: {} }));
  const [draft, setDraft] = useState("");
  const [jsonError, setJsonError] = useState("");
  const [fieldError, setFieldError] = useState("");
  const [showEnv, setShowEnv] = useState(false);
  const [saving, setSaving] = useState(false);

  /** @param {Partial<FormState>} patch */
  const update = (patch) => {
    setForm((current) => ({ ...current, ...patch }));
    setFieldError("");
  };

  /** @param {"form"|"json"} next */
  const switchMode = (next) => {
    if (next === mode) return;
    if (next === "json") {
      setDraft(formToJsonDraft(form));
      setJsonError("");
      setMode("json");
      return;
    }
    try {
      setForm(jsonDraftToForm(draft, form));
      setJsonError("");
      setMode("form");
    } catch (failure) {
      setJsonError(jsonMessage(failure));
    }
  };

  const resolved = (() => {
    if (mode === "form") return form;
    if (!draft.trim()) return null;
    try {
      return jsonDraftToForm(draft, form);
    } catch {
      return null;
    }
  })();
  const canSave =
    !saving && !!resolved && !!resolved.name.trim() && !!(resolved.type === "stdio" ? resolved.command.trim() : resolved.url.trim());

  const submit = async () => {
    let next = form;
    if (mode === "json") {
      try {
        next = jsonDraftToForm(draft, form);
      } catch (failure) {
        setJsonError(jsonMessage(failure));
        return;
      }
      setForm(next);
      setJsonError("");
    } else {
      // 原版对写坏的环境变量 / 请求头静默丢弃；这里拦下，免得已有配置被吞掉
      const text = next.type === "stdio" ? next.env : next.headers;
      if (text.trim() && !isRecord(parseJson(text))) {
        setShowEnv(true);
        setFieldError(t("mcp.form.jsonParseError"));
        return;
      }
    }
    setSaving(true);
    try {
      await onSave(next);
    } finally {
      setSaving(false);
    }
  };

  const stdio = form.type === "stdio";
  const envLabel = t(stdio ? "mcp.form.envOptional" : "mcp.form.headersOptional");
  const scopePicker = html`<div class="st-form-scope">
    <span>${t("mcp.form.scope")}</span>
    <${ScopeMenu} value=${scope} options=${options} disabled=${!!initial} onChange=${onScopeChange} />
  </div>`;

  return html`<div class="st-form-view">
    <div class="st-form-top">
      <div class="auto-head">
        <button class="icon-btn" aria-label=${t("mcp.form.back")} title=${t("mcp.form.back")} onClick=${onCancel}>
          <${Icon} name="arrow-left" />
        </button>
        <span class="auto-head-text">
          <span class="auto-head-title">${t(initial ? "mcp.form.editTitle" : "mcp.form.createTitle")}</span>
          <span class="st-sub">${t(initial ? "mcp.form.editDescription" : "mcp.form.createDescription")}</span>
        </span>
      </div>
      <div class="seg small" role="tablist">
        ${[
          ["form", t("mcp.form.mode.form")],
          ["json", "JSON"],
        ].map(
          ([key, label]) => html`<button
            role="tab"
            aria-selected=${mode === key}
            class=${mode === key ? "active" : ""}
            onClick=${() => switchMode(/** @type {"form"|"json"} */ (key))}
          >
            ${label}
          </button>`,
        )}
      </div>
    </div>
    <div class="st-form-card">
      ${mode === "json"
        ? html`<div class="st-form-split end">${scopePicker}</div>
            <${Field} label=${t("mcp.form.fullConfig")}>
              <textarea
                class="st-json"
                rows="16"
                spellcheck="false"
                aria-label=${t("mcp.form.fullConfig")}
                placeholder=${JSON_PLACEHOLDER}
                value=${draft}
                onInput=${(/** @type {Event} */ e) => {
                  setDraft(valueOf(e));
                  if (jsonError) setJsonError("");
                }}
              ></textarea>
            <//>
            <p class="st-form-hint">
              ${t("mcp.form.pasteHintPrefix")} <code>${'{"server-name": {...}}'}</code> ${t("mcp.form.pasteHintMiddle")}${" "}
              <code>${'{"mcpServers": {"server-name": {...}}}'}</code>${t("mcp.form.pasteHintSuffix")}
            </p>
            ${jsonError ? html`<p class="st-form-error">${jsonError}</p>` : null}`
        : html`<div class="st-form-split">
              <${Field} label=${t("mcp.form.name")} narrow>
                <input
                  aria-label=${t("mcp.form.name")}
                  placeholder="my-mcp-server"
                  value=${form.name}
                  disabled=${!!initial}
                  onInput=${(/** @type {Event} */ e) => update({ name: valueOf(e) })}
                />
              <//>
              ${scopePicker}
            </div>
            <${Field} label=${t("mcp.form.type")} narrow>
              <select aria-label=${t("mcp.form.type")} value=${form.type} onChange=${(/** @type {Event} */ e) => update({ type: valueOf(e) })}>
                <option value="stdio">${t("mcp.form.type.stdio")}</option>
                <option value="http">HTTP</option>
                <option value="sse">${t("mcp.form.type.sse")}</option>
                ${form.type === "streamableHttp" ? html`<option value="streamableHttp">Streamable HTTP</option>` : null}
              </select>
            <//>
            <${Field} label=${t("mcp.form.timeoutMs")} narrow>
              <input
                type="number"
                min="1"
                inputmode="numeric"
                aria-label=${t("mcp.form.timeoutMs")}
                placeholder="30000"
                value=${form.timeoutMs}
                onInput=${(/** @type {Event} */ e) => update({ timeoutMs: valueOf(e) })}
              />
            <//>
            ${form.type !== "sse"
              ? // SSE 固定走旧版协商，这个设置对它无效
                html`<${Field} label=${t("mcp.form.protocolVersion")} narrow>
                  <select
                    aria-label=${t("mcp.form.protocolVersion")}
                    value=${form.protocolVersion || "auto"}
                    onChange=${(/** @type {Event} */ e) => {
                      const value = valueOf(e);
                      update({ protocolVersion: value === "auto" ? "" : value });
                    }}
                  >
                    <option value="auto">${t("mcp.form.protocolVersion.auto")}</option>
                    <option value="legacy">${t("mcp.form.protocolVersion.legacy")}</option>
                    <option value="2026-07-28">${t("mcp.form.protocolVersion.modern")}</option>
                  </select>
                <//>`
              : null}
            ${stdio
              ? html`<${Field} label=${t("mcp.form.command")}>
                    <input
                      aria-label=${t("mcp.form.command")}
                      placeholder="npx"
                      value=${form.command}
                      onInput=${(/** @type {Event} */ e) => update({ command: valueOf(e) })}
                    />
                  <//>
                  <${Field} label=${t("mcp.form.args")}>
                    <input
                      aria-label=${t("mcp.form.args")}
                      placeholder="-y @modelcontextprotocol/server-memory"
                      value=${form.args}
                      onInput=${(/** @type {Event} */ e) => update({ args: valueOf(e) })}
                    />
                  <//>`
              : html`<${Field} label="URL">
                  <input
                    aria-label="URL"
                    placeholder="https://mcp.example.com/mcp"
                    value=${form.url}
                    onInput=${(/** @type {Event} */ e) => update({ url: valueOf(e) })}
                  />
                <//>`}
            <div class="st-form-env">
              <button class="st-form-toggle" aria-expanded=${showEnv} onClick=${() => setShowEnv(!showEnv)}>
                <${Icon} name=${showEnv ? "chevron-up" : "chevron-down"} />${envLabel}
              </button>
              ${showEnv
                ? html`<textarea
                    rows="4"
                    spellcheck="false"
                    aria-label=${envLabel}
                    placeholder=${stdio ? '{\n  "MY_API_KEY": "your-key"\n}' : '{\n  "Authorization": "Bearer your-token"\n}'}
                    value=${stdio ? form.env : form.headers}
                    onInput=${(/** @type {Event} */ e) => update(stdio ? { env: valueOf(e) } : { headers: valueOf(e) })}
                  ></textarea>`
                : null}
              ${fieldError ? html`<p class="st-form-error">${fieldError}</p>` : null}
            </div>`}
      <div class="st-form-actions">
        ${onDelete
          ? html`<button class="st-danger-link" onClick=${onDelete}><${Icon} name="trash" />${t("common.delete")}</button>`
          : null}
        <span class="auto-spacer"></span>
        <button class="confirm-btn" disabled=${!canSave} onClick=${submit}>${t("common.save")}</button>
        <button class="ghost-btn" onClick=${onCancel}>${t("common.cancel")}</button>
      </div>
    </div>
  </div>`;
}
