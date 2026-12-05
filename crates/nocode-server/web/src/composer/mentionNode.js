// @ts-check
// 输入框里的提及 chip（照原版 PromptMentionNode）：token 模式的 TextNode，整个删、前后不能接着打字；
// 编辑器里的文字是显示名（光标偏移按它算），发送和复制时换成它的 markdown 写法。
import { $applyNodeReplacement, TextNode } from "lexical";
import { mentionIcon } from "./mentions.js";

/** @typedef {import("./mentions.js").Mention} Mention */

/** @param {HTMLElement} dom @param {Mention} mention */
function decorate(dom, mention) {
  dom.className = `mention-chip mention-chip-${mention.kind}`;
  dom.spellcheck = false;
  dom.title = mention.target || "";
  dom.style.setProperty("--mention-icon", mentionIcon(mention.kind));
}

export class MentionNode extends TextNode {
  static getType() {
    return "mention";
  }

  /** @param {MentionNode} node */
  static clone(node) {
    return new MentionNode(node.__mention, node.__key);
  }

  /** @param {any} json */
  static importJSON(json) {
    return $createMentionNode(json.mention).updateFromJSON(json);
  }

  /** @param {Mention} mention @param {string} [key] */
  constructor(mention, key) {
    super(mention.label, key);
    /** @type {Mention} */
    this.__mention = mention;
  }

  exportJSON() {
    return { ...super.exportJSON(), type: "mention", mention: this.getLatest().__mention };
  }

  /** @param {import("lexical").EditorConfig} config */
  createDOM(config) {
    const dom = super.createDOM(config);
    decorate(dom, this.__mention);
    return dom;
  }

  /** @param {MentionNode} prev @param {HTMLElement} dom @param {import("lexical").EditorConfig} config */
  updateDOM(prev, dom, config) {
    const replace = super.updateDOM(/** @type {any} */ (prev), dom, config);
    if (prev.__mention !== this.__mention) decorate(dom, this.__mention);
    return replace;
  }

  getMarkdown() {
    return this.getLatest().__mention.markdown;
  }

  isTextEntity() {
    return true;
  }

  canInsertTextBefore() {
    return false;
  }

  canInsertTextAfter() {
    return false;
  }
}

/** @param {Mention} mention */
export function $createMentionNode(mention) {
  const node = new MentionNode(mention);
  node.setMode("token");
  return $applyNodeReplacement(node);
}

/** @param {import("lexical").LexicalNode|null|undefined} node @returns {node is MentionNode} */
export function $isMentionNode(node) {
  return node instanceof MentionNode;
}
