// @ts-check
// 子代理的颜色（原版 `lib/subagentColors.ts`、`WorkflowAgentFace.tsx`）：设置里配了用配的，
// 没配按名字散列，和原版的头像共用一套色值。
import { signal } from "@preact/signals";
import { getJson, query } from "./api.js";

/** 设置页色板的顺序。 */
export const SUBAGENT_COLORS = ["yellow", "red", "orange", "green", "cyan", "blue", "purple", "pink"];

const FACE_COLORS = ["#54B9A6", "#F19D38", "#6464EF", "#885CF5", "#3C82F6", "#ED712E", "#EB4699", "#5BC67A", "#EA4045"];

/** @type {Record<string,string>} */
const COLOR_VALUES = {
  yellow: FACE_COLORS[1],
  red: FACE_COLORS[8],
  orange: FACE_COLORS[5],
  green: FACE_COLORS[7],
  cyan: FACE_COLORS[0],
  blue: FACE_COLORS[4],
  purple: FACE_COLORS[3],
  pink: FACE_COLORS[6],
};

/** 配置名的色值。 @param {string} color */
export function colorValue(color) {
  return COLOR_VALUES[color];
}

/** 小写名字 → 配置的颜色。 */
const configured = signal(/** @type {Map<string,string>} */ (new Map()));
/** 已经按哪个工作区拉过配置。 */
let loadedFor = /** @type {string|null} */ (null);

/**
 * 设置页拿到的子代理列表（带 name、color）。
 * @param {string} workspace @param {{name:string,color?:string|null}[]} rows
 */
export function rememberAgentColors(workspace, rows) {
  loadedFor = workspace;
  configured.value = new Map(
    rows.filter((row) => row.color).map((row) => [row.name.trim().toLowerCase(), /** @type {string} */ (row.color)]),
  );
}

/** 这个工作区的配置还没拉过就拉一次。 @param {string} workspace */
export function ensureAgentColors(workspace) {
  if (loadedFor === workspace) return;
  loadedFor = workspace;
  getJson(`/api/settings/subagents?${query({ workspace })}`).then(
    (data) => {
      if (loadedFor === workspace) rememberAgentColors(workspace, data.subagents || []);
    },
    () => {},
  );
}

/** 名字散列（原版 `avatarColor`）。 @param {string} name */
function hashedColor(name) {
  let hash = 0;
  for (const char of name) hash = (hash * 31 + (char.codePointAt(0) ?? 0)) % 360;
  return FACE_COLORS[hash % FACE_COLORS.length];
}

/** 子代理的身份色：配了用配的，没配按名字散列（原版 Agent 卡片的做法）。 @param {string} name */
export function agentColor(name) {
  const color = configured.value.get(name.trim().toLowerCase());
  return (color && COLOR_VALUES[color]) || hashedColor(name);
}
