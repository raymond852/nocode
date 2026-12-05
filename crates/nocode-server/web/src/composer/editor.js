// @ts-check
// 输入框编辑器：Lexical 纯文本加提及 chip（原版 LexicalChatInput 里用到的那部分）。
// Preact 只渲染外壳，里面的 contenteditable 归 Lexical 管，Preact 不往里放子节点。
import { useLayoutEffect, useRef, useState } from "preact/hooks";
import {
  $createLineBreakNode,
  $createParagraphNode,
  $createTextNode,
  $getCharacterOffsets,
  $getNodeByKey,
  $getRoot,
  $getSelection,
  $isElementNode,
  $isRangeSelection,
  $isTextNode,
  $setSelection,
  COMMAND_PRIORITY_HIGH,
  COMMAND_PRIORITY_LOW,
  COPY_COMMAND,
  CUT_COMMAND,
  HISTORY_MERGE_TAG,
  KEY_BACKSPACE_COMMAND,
  KEY_DOWN_COMMAND,
  PASTE_COMMAND,
  PASTE_TAG,
  SELECTION_CHANGE_COMMAND,
  createEditor,
  mergeRegister,
} from "lexical";
import { registerPlainText } from "@lexical/plain-text";
import { createEmptyHistoryState, registerHistory } from "@lexical/history";
import { html } from "../core/html.js";
import { $createMentionNode, $isMentionNode, MentionNode } from "./mentionNode.js";
import { mentionTrigger, parseMentions } from "./mentions.js";

/** @typedef {import("./mentions.js").Mention} Mention */
/** @typedef {import("lexical").LexicalNode} LexicalNode */
/** @typedef {import("lexical").RangeSelection} RangeSelection */
/** @typedef {import("lexical").PointType} PointType */
/**
 * 光标前正在输入的触发词。`key` 是它所在的文字节点，`atStart` 表示它写在整个输入的开头（命令只在开头生效）。
 * @typedef {{trigger:string,q:string,start:number,end:number,key:string,atStart:boolean}} Trigger
 */
/**
 * @typedef {object} PromptHandle
 * @property {()=>string} getMarkdown 发送用的文字：chip 换成 markdown 写法
 * @property {(text:string)=>void} setMarkdown 整个换掉，能还原成 chip 的链接还原
 * @property {(text:string)=>void} insertMarkdown 在光标处插入
 * @property {(mention:Mention)=>void} insertMention 在光标处插入 chip，前面紧挨文字时补空格
 * @property {(mention:Mention)=>void} replaceTrigger 把正在输入的触发词换成 chip
 * @property {()=>void} focus
 */
/**
 * @typedef {object} PromptProps
 * @property {{current:PromptHandle|null}} handle
 * @property {string} [initial]
 * @property {string} [placeholder]
 * @property {string} [label] 无障碍名称，不传就用占位文字
 * @property {string} [id]
 * @property {string} [class] 外壳的 class
 * @property {string} [inputClass] 可编辑区的 class
 * @property {boolean} [disabled]
 * @property {(text:string)=>void} [onChange]
 * @property {(trigger:Trigger|null)=>void} [onTrigger] 不传就不找触发词（编辑框没有提及面板）
 * @property {(e:KeyboardEvent)=>void} [onKeyDown] 捕获阶段，先于 Lexical：面板导航和发送在这里拦
 * @property {(files:File[])=>void} [onPasteFiles]
 * @property {()=>void} [onBlur]
 */

/** markdown 写法 → 节点：能还原成 chip 的链接变 chip，换行变换行节点。 @param {string} text */
function $nodesFromMarkdown(text) {
  /** @type {LexicalNode[]} */
  const nodes = [];
  text
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .forEach((line, index) => {
      if (index) nodes.push($createLineBreakNode());
      for (const part of parseMentions(line)) nodes.push(typeof part === "string" ? $createTextNode(part) : $createMentionNode(part));
    });
  return nodes;
}

/** 原版 $getPromptMarkdown：编辑器里的文字用于光标，发送时 chip 换成它的 markdown。 @param {LexicalNode} node @returns {string} */
function $markdownOf(node) {
  if ($isMentionNode(node)) return node.getMarkdown();
  if (!$isElementNode(node)) return node.getTextContent();
  const children = node.getChildren();
  return children
    .map((child, index) => $markdownOf(child) + ($isElementNode(child) && !child.isInline() && index < children.length - 1 ? "\n\n" : ""))
    .join("");
}

/** 原版 $getPromptSelectionMarkdown：只把选中的 chip 换成 markdown。 @param {RangeSelection} selection */
function $selectionMarkdown(selection) {
  const nodes = selection.getNodes();
  const [anchorOffset, focusOffset] = $getCharacterOffsets(selection);
  const forward = selection.anchor.isBefore(selection.focus);
  const start = forward ? anchorOffset : focusOffset;
  const end = forward ? focusOffset : anchorOffset;
  let result = "";
  let previousWasElement = true;
  nodes.forEach((node, index) => {
    if ($isElementNode(node) && !node.isInline()) {
      if (!previousWasElement) result += "\n";
      previousWasElement = !node.isEmpty();
      return;
    }
    previousWasElement = false;
    let text = node.getTextContent();
    if ($isTextNode(node)) {
      let from = index === 0 ? start : 0;
      let to = index === nodes.length - 1 ? end : text.length;
      // 两个 element 端点包住同一个文字节点时，偏移是子节点序号而不是字符
      if (nodes.length === 1 && selection.anchor.type === "element" && selection.focus.type === "element" && selection.anchor.offset !== selection.focus.offset) {
        from = 0;
        to = text.length;
      }
      text = text.slice(from, to);
      if (text && $isMentionNode(node)) text = node.getMarkdown();
    }
    result += text;
  });
  return result;
}

/** 原版 $getAtomicPromptSelection：复制、剪切时选区碰到 chip 就整个算进去，只碰到边界的不扩。 @param {RangeSelection} selection */
function $atomicSelection(selection) {
  const atomic = selection.clone();
  const [start, end] = atomic.isBackward() ? [atomic.focus, atomic.anchor] : [atomic.anchor, atomic.focus];
  const startNode = start.getNode();
  const endNode = end.getNode();
  if (start.type === "text" && $isMentionNode(startNode) && start.offset < startNode.getTextContentSize()) start.set(start.key, 0, "text");
  if (end.type === "text" && $isMentionNode(endNode) && end.offset > 0) end.set(end.key, endNode.getTextContentSize(), "text");
  return atomic;
}

/** @returns {Trigger|null} */
function $trigger() {
  const selection = $getSelection();
  if (!$isRangeSelection(selection) || !selection.isCollapsed() || selection.anchor.type !== "text") return null;
  const node = selection.anchor.getNode();
  if (!$isTextNode(node) || $isMentionNode(node)) return null;
  const offset = selection.anchor.offset;
  const found = mentionTrigger(node.getTextContent(), offset);
  if (!found) return null;
  const atStart = found.start === 0 && !node.getPreviousSibling() && !node.getParent()?.getPreviousSibling();
  return { ...found, end: offset, key: node.getKey(), atStart };
}

/** 没有选区时（输入框没拿过焦点）放到末尾。 @returns {RangeSelection} */
function $rangeSelection() {
  const selection = $getSelection();
  if ($isRangeSelection(selection)) return selection;
  const root = $getRoot();
  let paragraph = root.getLastChild();
  if (!$isElementNode(paragraph)) {
    paragraph = $createParagraphNode();
    root.append(paragraph);
  }
  paragraph.selectEnd();
  return /** @type {RangeSelection} */ ($getSelection());
}

/** @param {PointType} point */
function $charBefore(point) {
  const node = point.getNode();
  if (point.type === "text" && point.offset > 0) return node.getTextContent()[point.offset - 1];
  const previous = point.type === "text" ? node.getPreviousSibling() : $isElementNode(node) ? node.getChildAtIndex(point.offset - 1) : null;
  return previous ? previous.getTextContent().slice(-1) : "";
}

/** chip 后面总跟一个空格，光标落在空格后面。 @param {Mention} mention @param {boolean} pad */
function $insertMention(mention, pad) {
  const selection = $rangeSelection();
  const space = $createTextNode(" ");
  const nodes = [$createMentionNode(mention), space];
  const before = $charBefore(selection.isBackward() ? selection.focus : selection.anchor);
  if (pad && before && !/\s/.test(before)) nodes.unshift($createTextNode(" "));
  selection.insertNodes(nodes);
  space.selectEnd();
}

/** @param {string} text */
function $setMarkdown(text) {
  const root = $getRoot();
  root.clear();
  const paragraph = $createParagraphNode();
  paragraph.append(...$nodesFromMarkdown(text));
  root.append(paragraph);
  paragraph.selectEnd();
}

/**
 * 光标放到 chip 前面或后面。旁边是普通文字时放进那段文字里：从 chip 的边上打字、组字，Lexical 会把 chip 整个换掉。
 * @param {import("./mentionNode.js").MentionNode} chip @param {boolean} after
 */
function $placeBeside(chip, after) {
  const sibling = after ? chip.getNextSibling() : chip.getPreviousSibling();
  if ($isTextNode(sibling) && !$isMentionNode(sibling)) {
    const offset = after ? 0 : sibling.getTextContentSize();
    sibling.select(offset, offset);
  } else if (after) chip.selectEnd();
  else chip.selectStart();
}

/** 光标往这个方向紧挨着的 chip。 @param {PointType} point @param {boolean} forward */
function $mentionBeside(point, forward) {
  const node = point.getNode();
  if ($isMentionNode(node)) return (forward ? point.offset < node.getTextContentSize() : point.offset > 0) ? node : null;
  /** @type {LexicalNode|null} */
  let next = null;
  if ($isTextNode(node)) {
    if (forward && point.offset === node.getTextContentSize()) next = node.getNextSibling();
    if (!forward && point.offset === 0) next = node.getPreviousSibling();
  } else if ($isElementNode(node)) {
    next = node.getChildAtIndex(forward ? point.offset : point.offset - 1);
  }
  return $isMentionNode(next) ? next : null;
}

/** 点进 chip 中间时，光标挪到离得近的那一边。 */
function $snapOutOfMention() {
  const selection = $getSelection();
  if (!$isRangeSelection(selection) || !selection.isCollapsed()) return;
  const node = selection.anchor.getNode();
  if (!$isMentionNode(node)) return;
  const offset = selection.anchor.offset;
  const size = node.getTextContentSize();
  const after = offset * 2 >= size;
  const sibling = after ? node.getNextSibling() : node.getPreviousSibling();
  if ((offset > 0 && offset < size) || ($isTextNode(sibling) && !$isMentionNode(sibling))) $placeBeside(node, after);
}

/**
 * @param {HTMLElement} root
 * @param {{current:PromptProps}} latest
 * @param {(empty:boolean)=>void} setEmpty
 */
function createPromptEditor(root, latest, setEmpty) {
  const editor = createEditor({
    namespace: "nocode-prompt",
    nodes: [MentionNode],
    theme: { paragraph: "prompt-paragraph" },
    onError: (error) => console.error(error),
  });
  editor.setRootElement(root);
  root.contentEditable = String(editor.isEditable());
  let lastText = "";
  let lastTrigger = "";

  /** @param {()=>void} fn */
  const update = (fn) => editor.update(fn, { discrete: true });

  /** @param {ClipboardEvent|KeyboardEvent|null} event @param {boolean} cut */
  const copy = (event, cut) => {
    const selection = $getSelection();
    const data = event && "clipboardData" in event ? event.clipboardData : null;
    if (!event || !data || !$isRangeSelection(selection) || selection.isCollapsed()) return false;
    const atomic = $atomicSelection(selection);
    // 写剪贴板失败也要吃掉事件：交回去的话默认的剪切照样会删掉选中的内容
    event.preventDefault();
    try {
      data.setData("text/plain", $selectionMarkdown(atomic));
    } catch {
      return true;
    }
    if (cut && editor.isEditable()) {
      $setSelection(atomic);
      atomic.removeText();
    }
    return true;
  };

  const dispose = mergeRegister(
    registerPlainText(editor),
    registerHistory(editor, createEmptyHistoryState(), 300),
    editor.registerEditableListener((editable) => {
      root.contentEditable = String(editable);
    }),
    editor.registerUpdateListener(({ editorState, dirtyElements, dirtyLeaves }) => {
      editorState.read(() => {
        if (dirtyElements.size || dirtyLeaves.size) {
          setEmpty($getRoot().getTextContent() === "");
          const text = $markdownOf($getRoot());
          if (text !== lastText) {
            lastText = text;
            latest.current.onChange?.(text);
          }
        }
        const onTrigger = latest.current.onTrigger;
        if (!onTrigger) return;
        // 输入法组字期间不弹面板，组完再按选定的字找
        const trigger = editor.isComposing() ? null : $trigger();
        const signature = trigger ? JSON.stringify(trigger) : "";
        if (signature === lastTrigger) return;
        lastTrigger = signature;
        onTrigger(trigger);
      });
    }),
    // 左右键（含 Option 按词跳）一次跨过整个 chip，光标不停进 chip 的文字里
    editor.registerCommand(
      KEY_DOWN_COMMAND,
      (event) => {
        if ((event.key !== "ArrowLeft" && event.key !== "ArrowRight") || event.shiftKey || event.metaKey || event.ctrlKey) return false;
        const selection = $getSelection();
        if (!$isRangeSelection(selection) || !selection.isCollapsed()) return false;
        const forward = event.key === "ArrowRight";
        const chip = $mentionBeside(selection.anchor, forward);
        if (!chip) return false;
        event.preventDefault();
        $placeBeside(chip, forward);
        return true;
      },
      COMMAND_PRIORITY_HIGH,
    ),
    editor.registerCommand(
      SELECTION_CHANGE_COMMAND,
      () => {
        if (!editor.isComposing()) $snapOutOfMention();
        return false;
      },
      COMMAND_PRIORITY_LOW,
    ),
    // 原版：光标正好在 chip 后面补的那个空格后面时，一次删掉空格和 chip，不用按两下
    editor.registerCommand(
      KEY_BACKSPACE_COMMAND,
      (event) => {
        const selection = $getSelection();
        if (!$isRangeSelection(selection) || !selection.isCollapsed() || selection.anchor.type !== "text") return false;
        const node = selection.anchor.getNode();
        if (!$isTextNode(node) || node.getTextContent() !== " " || selection.anchor.offset !== 1) return false;
        const chip = node.getPreviousSibling();
        if (!$isMentionNode(chip)) return false;
        event?.preventDefault();
        const parent = chip.getParentOrThrow();
        const index = chip.getIndexWithinParent();
        chip.remove();
        node.remove();
        const previous = parent.getChildAtIndex(index - 1);
        if ($isTextNode(previous)) previous.selectEnd();
        else parent.select(index, index);
        return true;
      },
      COMMAND_PRIORITY_HIGH,
    ),
    editor.registerCommand(COPY_COMMAND, (event) => copy(event, false), COMMAND_PRIORITY_HIGH),
    editor.registerCommand(CUT_COMMAND, (event) => copy(event, true), COMMAND_PRIORITY_HIGH),
    // 粘贴只取纯文字，能还原成 chip 的链接写法还原；带文件的交给附件
    editor.registerCommand(
      PASTE_COMMAND,
      (event) => {
        const data = event instanceof ClipboardEvent ? event.clipboardData : null;
        if (!data) return false;
        event.preventDefault();
        const files = [...data.files];
        if (files.length) {
          latest.current.onPasteFiles?.(files);
          return true;
        }
        const text = data.getData("text/plain");
        if (!text) return true;
        editor.update(
          () => {
            const selection = $getSelection();
            if ($isRangeSelection(selection)) selection.insertNodes($nodesFromMarkdown(text));
          },
          { tag: PASTE_TAG },
        );
        return true;
      },
      COMMAND_PRIORITY_HIGH,
    ),
  );

  // 恢复的草稿不进撤销栈：第一下撤销不该把它清空。打开就拿焦点，光标在末尾（同原来的输入框）
  editor.update(() => $setMarkdown(latest.current.initial || ""), { discrete: true, tag: HISTORY_MERGE_TAG });
  editor.focus();

  /** @type {PromptHandle} */
  const handle = {
    getMarkdown: () => editor.read(() => $markdownOf($getRoot())),
    setMarkdown: (text) => update(() => $setMarkdown(text)),
    insertMarkdown: (text) => update(() => $rangeSelection().insertNodes($nodesFromMarkdown(text))),
    insertMention: (mention) => update(() => $insertMention(mention, true)),
    replaceTrigger: (mention) =>
      update(() => {
        const trigger = $trigger();
        const node = trigger && $getNodeByKey(trigger.key);
        const selection = $getSelection();
        if (trigger && $isTextNode(node) && $isRangeSelection(selection)) selection.setTextNodeRange(node, trigger.start, node, trigger.end);
        $insertMention(mention, !trigger);
      }),
    focus: () => editor.focus(),
  };
  return {
    editor,
    handle,
    dispose: () => {
      dispose();
      editor.setRootElement(null);
    },
  };
}

/** @param {PromptProps} props */
export function PromptInput(props) {
  const rootRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const editorRef = useRef(/** @type {import("lexical").LexicalEditor|null} */ (null));
  const latest = useRef(props);
  latest.current = props;
  const [empty, setEmpty] = useState(!props.initial);

  useLayoutEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const { editor, handle, dispose } = createPromptEditor(root, latest, setEmpty);
    editorRef.current = editor;
    props.handle.current = handle;
    return () => {
      dispose();
      editorRef.current = null;
      if (props.handle.current === handle) props.handle.current = null;
    };
  }, []);

  useLayoutEffect(() => {
    editorRef.current?.setEditable(!props.disabled);
  }, [props.disabled]);

  return html`<div class=${"prompt-host" + (props.class ? ` ${props.class}` : "")} onKeyDownCapture=${(/** @type {KeyboardEvent} */ e) => latest.current.onKeyDown?.(e)}>
    <div
      ref=${rootRef}
      id=${props.id}
      class=${"prompt-input" + (props.inputClass ? ` ${props.inputClass}` : "")}
      role="textbox"
      aria-multiline="true"
      aria-label=${props.label || props.placeholder}
      onBlur=${() => latest.current.onBlur?.()}
    ></div>
    ${empty && props.placeholder ? html`<div class="prompt-placeholder" aria-hidden="true">${props.placeholder}</div>` : null}
  </div>`;
}
