// @ts-check
// 附件：图片走 base64 图片块，其它文件先上传到工作区。
import { query } from "../core/api.js";
import { t } from "../core/i18n.js";
import { toast } from "../core/ui.js";

export const MAX_CHAT_ATTACHMENTS = 8;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
const IMAGE_TYPES = new Set(["image/png", "image/jpeg", "image/gif", "image/webp"]);

let nextId = 1;

/** @param {File} file @returns {Promise<string>} */
function readBase64(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result).split(",", 2)[1] || "");
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

/** 线上形状：图片内联成 data URL，其它文件引用上传后的工作区路径。 @param {any} attachment */
export function toWire(attachment) {
  const { kind, name, media_type: mimeType } = attachment;
  if (kind === "image") {
    return { type: "image", content: `data:${mimeType};base64,${attachment.data}`, filename: name, mimeType };
  }
  return { type: "file", path: attachment.path, filename: name, mimeType: mimeType || undefined };
}

/** 把队列项的附件还原成输入框里的样子。 @param {any} wire */
export function fromWire(wire) {
  const id = `a${nextId++}`;
  const name = wire.filename || wire.path || "";
  const image = wire.type === "image" && wire.content ? splitDataUrl(wire.content) : null;
  if (image) return { id, kind: "image", name, status: "ready", ...image };
  return { id, kind: "file", name, media_type: wire.mimeType, path: wire.path, status: "ready" };
}

/** `data:<类型>;base64,<内容>` → 图片块。不是这个形状时返回 null。 @param {string} url */
export function splitDataUrl(url) {
  const match = /^data:([^;,]+);base64,(.*)$/s.exec(url);
  return match ? { media_type: match[1], data: match[2] } : null;
}

/**
 * 处理一批文件。`update` 收到每次状态变化后的完整附件表。
 * @param {File[]} files
 * @param {string} workspace
 * @param {()=>any[]} current
 * @param {(next:any[])=>void} update
 */
export async function addFiles(files, workspace, current, update) {
  for (const file of files) {
    if (current().length >= MAX_CHAT_ATTACHMENTS) {
      toast(t("attach.limit", { count: MAX_CHAT_ATTACHMENTS }), "error");
      return;
    }
    const id = `a${nextId++}`;
    const name = file.name || "image.png";
    if (IMAGE_TYPES.has(file.type)) {
      if (file.size > MAX_IMAGE_BYTES) {
        toast(t("attach.tooLarge", { name }), "error");
        continue;
      }
      update([...current(), { id, kind: "image", name, media_type: file.type, status: "uploading" }]);
      try {
        const data = await readBase64(file);
        update(current().map((a) => (a.id === id ? { ...a, data, status: "ready" } : a)));
      } catch {
        update(current().filter((a) => a.id !== id));
        toast(t("attach.failed", { name }), "error");
      }
      continue;
    }
    update([...current(), { id, kind: "file", name, media_type: file.type, status: "uploading" }]);
    try {
      const response = await fetch(`/api/workspace/attach?${query({ workspace, name })}`, { method: "POST", body: file });
      if (!response.ok) throw new Error(await response.text());
      const { path } = await response.json();
      update(current().map((a) => (a.id === id ? { ...a, path, status: "ready" } : a)));
    } catch (error) {
      update(current().filter((a) => a.id !== id));
      toast(`${t("attach.failed", { name })} ${/** @type {Error} */ (error).message}`, "error");
    }
  }
}
