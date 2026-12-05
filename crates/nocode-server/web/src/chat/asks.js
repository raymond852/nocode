// @ts-check
// 底部询问卡：权限、提问、计划审批。并发工具可能同时发起多个，按队列逐个展示。
import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { isComposing, toast } from "../core/ui.js";
import { DiffView, lineDiff } from "./diff.js";
import { langOf } from "./highlight.js";
import { PlanBody } from "./tools.js";
import { inputPath, toolKind } from "./toolkind.js";

/**
 * 主输入框上的卡片带 id，辅助对话里的同一张卡片只用 class（样式两边一样）。
 * @param {boolean} main @param {string} id
 */
const mainId = (main, id) => (main ? id : undefined);

/** @param {{ask:any,main:boolean}} props */
function PermissionBody({ ask, main }) {
  const detail = ask.detail || {};
  const kind = toolKind(ask.tool);
  const id = mainId(main, "perm-detail");
  if (kind === "execute" && detail.command) return html`<pre id=${id} class="perm-detail">${detail.command}</pre>`;
  if (kind === "edit") {
    const path = inputPath(detail);
    const rows = typeof detail.content === "string"
      ? lineDiff("", detail.content)
      : lineDiff(detail.old_string ?? "", detail.new_string ?? "");
    return html`<${DiffView} rows=${rows} path=${path} lang=${langOf(path)} />`;
  }
  if (kind === "web" && detail.url) return html`<pre id=${id} class="perm-detail">${detail.url}</pre>`;
  const text = ask.title || JSON.stringify(detail, null, 2);
  return html`<pre id=${id} class="perm-detail">${text}</pre>`;
}

/** 拒绝说明长度上限（原版 MAX_PERMISSION_FEEDBACK_CHARS）。 */
const MAX_FEEDBACK_CHARS = 4096;

const PERMISSION_OPTIONS = [
  { decision: "allow", label: "perm.allowOnce", desc: "perm.allowOnceDesc" },
  { decision: "allow_always", label: "perm.allowSession", desc: "perm.allowSessionDesc", remembered: true },
  { decision: "allow_project", label: "perm.allowProject", desc: "perm.allowProjectDesc", remembered: true },
  { decision: "deny", label: "perm.deny", desc: "perm.denyDesc" },
];

/** 前缀只显示首行、最多 160 字，后面总跟「 …」：记住的是这个前缀开头的命令（原版 `formatPermissionRuleScope`）。 */
const RULE_PREFIX_MAX_CHARS = 160;

/** @param {string} prefix */
function rulePrefixLine(prefix) {
  const firstLine = prefix.split(/\r?\n/, 1)[0];
  return `${firstLine.slice(0, RULE_PREFIX_MAX_CHARS - 2).trimEnd()} …`;
}

/**
 * Bash 的「本项目」记住的是这条命令（或它的前缀），照原版改叫「始终允许此命令」；有前缀时逐行列出，代替说明。
 * @param {any} ask
 */
function permissionChoices(ask) {
  // 一次性确认记不住，不给「总是允许」
  const choices = PERMISSION_OPTIONS.filter((option) => !(ask.once_only && option.remembered));
  if (ask.tool !== "Bash") return choices;
  return choices.map((option) =>
    option.decision === "allow_project"
      ? {
          ...option,
          label: "chat.permission.allowCommand",
          desc: "chat.permission.allowCommand.description",
          prefixes: /** @type {string[]} */ (ask.rule_prefixes || []).map(rulePrefixLine),
        }
      : option,
  );
}

/** 选项的说明；有前缀时换成前缀列表。 @param {{desc:string,prefixes?:string[]}} option */
function optionDetail(option) {
  if (!option.prefixes?.length) return html`<span class="desc">${t(option.desc)}</span>`;
  return html`<span class="prefixes">${option.prefixes.map((line) => html`<code>${line}</code>`)}</span>`;
}

/** 选项列表持有焦点：方向键和 Tab 换选，Enter 确认，数字直达；最后一行是拒绝说明。 @param {{ask:any,main:boolean}} props */
function PermissionCard({ ask, main }) {
  const choices = permissionChoices(ask);
  const feedbackRow = choices.length;
  const [selected, setSelected] = useState(0);
  const [feedback, setFeedback] = useState("");
  const options = useRef(/** @type {(HTMLButtonElement|null)[]} */ ([]));
  const input = useRef(/** @type {HTMLTextAreaElement|null} */ (null));
  const inputFocused = useRef(false);
  const answer = (/** @type {string} */ decision, /** @type {string} [text] */ text) => {
    rpc("permission.response", { request_id: ask.request_id, decision, feedback: text || undefined }).catch((error) =>
      toast(error.message, "error"),
    );
  };
  useEffect(() => {
    setSelected(0);
    setFeedback("");
  }, [ask.request_id]);
  useEffect(() => {
    if (inputFocused.current) return;
    const frame = requestAnimationFrame(() => {
      if (inputFocused.current) return;
      if (selected === feedbackRow) input.current?.focus();
      else options.current[selected]?.focus();
    });
    return () => cancelAnimationFrame(frame);
  }, [ask.request_id, selected]);
  const move = (/** @type {number} */ delta) => {
    inputFocused.current = false;
    setSelected((index) => (index + delta + feedbackRow + 1) % (feedbackRow + 1));
  };
  const submitFeedback = () => {
    const text = feedback.trim();
    if (text) answer("deny", text);
  };
  const onOptionKey = (/** @type {KeyboardEvent} */ e) => {
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    if (e.key === String(feedbackRow + 1)) {
      e.preventDefault();
      setSelected(feedbackRow);
      return;
    }
    const shortcut = choices[Number(e.key) - 1];
    if (shortcut) {
      e.preventDefault();
      answer(shortcut.decision);
      return;
    }
    if (e.key === "ArrowUp" || e.key === "ArrowLeft" || (e.key === "Tab" && e.shiftKey)) {
      e.preventDefault();
      move(-1);
    } else if (e.key === "ArrowDown" || e.key === "ArrowRight" || e.key === "Tab") {
      e.preventDefault();
      move(1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      answer(choices[selected].decision);
    }
  };
  const onFeedbackKey = (/** @type {KeyboardEvent} */ e) => {
    e.stopPropagation();
    if (isComposing(e)) return;
    if (e.key === "ArrowUp" || e.key === "ArrowDown" || e.key === "Tab") {
      e.preventDefault();
      move(e.key === "ArrowUp" || (e.key === "Tab" && e.shiftKey) ? -1 : 1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      submitFeedback();
    } else if (e.key === "Escape") {
      e.preventDefault();
      input.current?.blur();
    }
  };
  return html`<div id=${mainId(main, "permission-card")} class="permission-card" role="alertdialog" aria-label=${ask.tool}>
    <div id=${mainId(main, "perm-title")} class="perm-title">${t("perm.title", { tool: ask.tool })}</div>
    <${PermissionBody} ask=${ask} main=${main} />
    <div class="perm-options" role="listbox" aria-label=${t("perm.title", { tool: ask.tool })}>
      ${choices.map(
        (option, index) => html`<button
          key=${option.decision}
          ref=${(/** @type {HTMLButtonElement|null} */ node) => (options.current[index] = node)}
          class=${"perm-option" + (selected === index ? " selected" : "")}
          role="option"
          aria-selected=${selected === index}
          tabIndex=${selected === index ? 0 : -1}
          onFocus=${() => setSelected(index)}
          onClick=${() => answer(option.decision)}
          onKeyDown=${onOptionKey}
        >
          <span class="num">${index + 1}.</span>
          <span class="label">${t(option.label)}${optionDetail(option)}</span>
        </button>`,
      )}
    </div>
    <div class=${"perm-feedback-row" + (selected === feedbackRow ? " selected" : "")} onClick=${() => input.current?.focus()}>
      <span class="num">${feedbackRow + 1}.</span>
      <textarea
        ref=${input}
        rows="1"
        value=${feedback}
        maxLength=${MAX_FEEDBACK_CHARS}
        aria-label=${t("perm.feedbackLabel")}
        placeholder=${t("perm.feedback")}
        onFocus=${() => {
          inputFocused.current = true;
          setSelected(feedbackRow);
        }}
        onBlur=${() => (inputFocused.current = false)}
        onInput=${(/** @type {Event} */ e) => setFeedback(/** @type {HTMLTextAreaElement} */ (e.currentTarget).value)}
        onKeyDown=${onFeedbackKey}
      ></textarea>
    </div>
  </div>`;
}

/** 最后一分钟才显示倒计时（原版 `ELICITATION_FINAL_MINUTE_MS`）。 */
const FINAL_MINUTE_MS = 60_000;

/**
 * 倒计时的秒数（原版 `getElicitationCountdownSeconds`）：停表、没在计时或还没到最后一分钟时是 null。
 * @param {any} auto 提问的 `auto_resolution` @param {number} now
 * @returns {number|null}
 */
function countdownSeconds(auto, now) {
  if (auto?.state !== "countdown" || typeof auto.deadline_at !== "number") return null;
  const remaining = auto.deadline_at - now;
  if (remaining <= 0 || remaining >= FINAL_MINUTE_MS) return null;
  return Math.max(1, Math.floor(remaining / 1000));
}

/** 下一次要刷新倒计时的间隔（原版 `getElicitationCountdownRefreshDelay`）。 @param {any} auto @param {number} now */
function countdownRefreshDelay(auto, now) {
  if (auto?.state !== "countdown" || typeof auto.deadline_at !== "number") return null;
  const remaining = auto.deadline_at - now;
  if (remaining <= 0) return null;
  if (remaining >= FINAL_MINUTE_MS) return remaining - (FINAL_MINUTE_MS - 1);
  const seconds = Math.max(1, Math.floor(remaining / 1000));
  if (seconds <= 1) return remaining;
  return Math.max(1, remaining - (seconds * 1000 - 1));
}

/** 截止时刻是服务端给的绝对时间：刷新页面、切回窗口都按它重算。 @param {any} auto */
function useCountdownSeconds(auto) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (auto?.state !== "countdown") return;
    let timer = 0;
    const schedule = () => {
      clearTimeout(timer);
      const current = Date.now();
      setNow(current);
      if (document.visibilityState === "hidden") return;
      const delay = countdownRefreshDelay(auto, current);
      if (delay !== null) timer = window.setTimeout(schedule, delay);
    };
    schedule();
    window.addEventListener("focus", schedule);
    document.addEventListener("visibilitychange", schedule);
    return () => {
      clearTimeout(timer);
      window.removeEventListener("focus", schedule);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [auto?.state, auto?.deadline_at]);
  return countdownSeconds(auto, now);
}

/**
 * 第一次操作卡片就停掉自动继续（原版 `onFirstInteraction`）：悬停、作答、导航、点倒计时都算。
 * 操作时还没开始计时的，等倒计时下发了再停。
 * @param {any} ask
 */
function useSnooze(ask) {
  const interacted = useRef(false);
  const sent = useRef(false);
  const send = () => {
    if (!interacted.current || sent.current || ask.auto_resolution?.state !== "countdown") return;
    sent.current = true;
    rpc("question.snooze", { request_id: ask.request_id }).then(
      (/** @type {any} */ result) => {
        if (!result?.snoozed) sent.current = false;
      },
      () => (sent.current = false),
    );
  };
  useEffect(send, [ask.auto_resolution?.state]);
  return () => {
    interacted.current = true;
    send();
  };
}

/** 一道题的草稿：勾了哪些选项，自己写了什么。 @typedef {{selected:string[],custom:string}} Draft */
/** @type {Draft} */
const EMPTY_DRAFT = { selected: [], custom: "" };

/** 这道题的回答：选项在前，自己写的在后（原版 `getQuestionAnswers`）。 @param {Draft|undefined} draft */
function draftAnswers(draft) {
  const custom = draft?.custom.trim();
  return [...(draft?.selected || []), ...(custom ? [custom] : [])];
}

/**
 * 只交真的答了的题（原版 `buildElicitationResponseContent`）：提问是可选的澄清，没答的让 agent 自己判断。
 * @param {any[]} questions @param {Record<number,Draft>} drafts
 */
function buildAnswers(questions, drafts) {
  /** @type {Record<string,string>} */
  const answers = {};
  questions.forEach((question, index) => {
    const list = draftAnswers(drafts[index]);
    if (list.length) answers[question.question] = list.join(", ");
  });
  return answers;
}

/**
 * 点一个选项（原版 `updateElicitationDraftsForOption`）：多选是勾上或取消，单选换成它并清掉自己写的回答。
 * @param {Record<number,Draft>} drafts @param {number} index @param {any} question @param {string} label
 */
function pickOption(drafts, index, question, label) {
  const draft = drafts[index] || EMPTY_DRAFT;
  const next = question.multiSelect
    ? {
        ...draft,
        selected: draft.selected.includes(label) ? draft.selected.filter((value) => value !== label) : [...draft.selected, label],
      }
    : { selected: [label], custom: "" };
  return { ...drafts, [index]: next };
}

/**
 * 切到一道题时焦点落在哪（原版 `getPreferredActiveOptionIndex`）：答过的回到答案上，没答过的不预选，
 * 免得把键盘焦点当成选中。
 * @param {any} question @param {Draft|undefined} draft
 */
function preferredActive(question, draft) {
  if (!question) return -1;
  const first = draft?.selected[0];
  if (first) {
    const at = question.options.findIndex((/** @type {any} */ option) => option.label === first);
    if (at >= 0) return at;
  }
  return draft?.custom.trim() ? question.options.length : -1;
}

/** 自定义回答的输入框随内容长高，五行后在框里滚动（原版 `max-h-[5lh]`）。 @param {HTMLTextAreaElement|null} el */
function fitCustomInput(el) {
  if (!el) return;
  el.style.height = "auto";
  el.style.height = `${el.scrollHeight}px`;
}

/**
 * 提问卡片（原版 `ElicitationDialog`）。键盘分三层：卡片本身（还没有焦点项时）、选项、自定义回答。
 * 单选点了就进下一题，最后一题直接提交；可以什么都不选就提交。
 * @param {{ask:any,main:boolean}} props
 */
function QuestionCard({ ask, main }) {
  const questions = ask.questions || [];
  const [index, setIndex] = useState(0);
  const [active, setActive] = useState(-1);
  const [drafts, setDrafts] = useState(/** @type {Record<number,Draft>} */ ({}));
  const cardRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const optionRefs = useRef(/** @type {(HTMLButtonElement|null)[]} */ ([]));
  const inputRef = useRef(/** @type {HTMLTextAreaElement|null} */ (null));
  const composing = useRef(false);
  const seconds = useCountdownSeconds(ask.auto_resolution);
  const interact = useSnooze(ask);

  const question = questions[index];
  const options = question?.options || [];
  const draft = drafts[index] || EMPTY_DRAFT;
  const optionCount = question ? options.length + 1 : 0;
  const last = index >= questions.length - 1;

  // 焦点跟着当前项走；没有焦点项时卡片自己拿焦点，方向键、Tab、Enter 才有人接。
  // 渲染完立刻挪：等到下一帧的话，连按的第二个键还落在旧元素上，会被丢掉。
  useLayoutEffect(() => {
    if (active < 0) cardRef.current?.focus();
    else if (active < options.length) optionRefs.current[active]?.focus();
    else inputRef.current?.focus();
  }, [active, index]);
  useEffect(() => fitCustomInput(inputRef.current), [index, draft.custom]);

  const respond = (/** @type {Record<string,string>} */ answers, /** @type {boolean} */ dismissed) =>
    rpc("question.response", { request_id: ask.request_id, answers, dismissed }).catch((error) => toast(error.message, "error"));
  const submitWith = (/** @type {Record<number,Draft>} */ next) => respond(buildAnswers(questions, next), false);
  /** 最后一题交卷，其余进下一题；用传进来的草稿，免得漏掉刚做的选择。 @param {Record<number,Draft>} next */
  const advanceFrom = (next) => {
    if (last) {
      submitWith(next);
      return;
    }
    setIndex(index + 1);
    setActive(preferredActive(questions[index + 1], next[index + 1]));
  };
  const select = (/** @type {string} */ label) => {
    interact();
    const next = pickOption(drafts, index, question, label);
    setDrafts(next);
    if (!question.multiSelect) advanceFrom(next);
  };
  /** 继续时自动选中焦点所在的选项（原版 `getDraftsWithAutoSelectedOption`）；从没移过焦点就是跳过这题。 */
  const withActivePicked = () => {
    if (!question || question.multiSelect || active < 0 || draftAnswers(drafts[index]).length) return drafts;
    const option = options[active];
    return option ? pickOption(drafts, index, question, option.label) : drafts;
  };
  const continueOrSubmit = () => {
    interact();
    const next = withActivePicked();
    if (next !== drafts) setDrafts(next);
    advanceFrom(next);
  };
  const goBack = () => {
    interact();
    const to = Math.max(index - 1, 0);
    setIndex(to);
    setActive(preferredActive(questions[to], drafts[to]));
  };
  const goNext = () => {
    if (last) return;
    continueOrSubmit();
  };
  const submit = () => {
    interact();
    submitWith(drafts);
  };
  const dismiss = () => {
    interact();
    respond({}, true);
  };
  /** 多题时 Esc 先回上一题，免得想改答案却把整个提问关掉。 */
  const escape = () => (index > 0 ? goBack() : dismiss());
  const move = (/** @type {number} */ direction) => {
    if (!optionCount) return;
    interact();
    setActive((current) => (current < 0 ? (direction > 0 ? 0 : optionCount - 1) : (current + direction + optionCount) % optionCount));
  };
  const typeCustom = (/** @type {string} */ value) => {
    interact();
    setDrafts((current) => {
      const previous = current[index] || EMPTY_DRAFT;
      return { ...current, [index]: { selected: question.multiSelect ? previous.selected : [], custom: value } };
    });
  };

  /** 选项上：方向键和 Tab 换项，空格选中（多选是勾选），Enter 单选选中、多选进下一题。 @param {KeyboardEvent} e */
  const onOptionKey = (e) => {
    switch (e.key) {
      case "ArrowUp":
      case "ArrowLeft":
        e.preventDefault();
        move(-1);
        return;
      case "ArrowDown":
      case "ArrowRight":
      case "Tab":
        e.preventDefault();
        move(e.shiftKey ? -1 : 1);
        return;
      case " ":
      case "Enter":
        e.preventDefault();
        if (active < 0) return;
        if (e.key === "Enter" && question.multiSelect) continueOrSubmit();
        else if (active < options.length) select(options[active].label);
        else inputRef.current?.focus();
        return;
      case "Escape":
        e.preventDefault();
        escape();
    }
  };
  /** 卡片本身（还没有焦点项）：方向键、Tab 进选项，Enter 直接继续。按钮上的键归按钮。 @param {KeyboardEvent} e */
  const onCardKey = (e) => {
    if (active >= 0 || e.target !== e.currentTarget) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp" || e.key === "Tab") {
      e.preventDefault();
      move(e.key === "ArrowUp" || (e.key === "Tab" && e.shiftKey) ? -1 : 1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      continueOrSubmit();
    } else if (e.key === "Escape") {
      e.preventDefault();
      escape();
    }
  };
  /** 自定义回答也是最后一个选项：上下键离开，Enter 进下一题或提交，输入法组字时都不管。 @param {KeyboardEvent} e */
  const onCustomKey = (e) => {
    e.stopPropagation();
    if (composing.current || isComposing(e)) return;
    if (e.key === "ArrowUp" || e.key === "ArrowDown") {
      e.preventDefault();
      move(e.key === "ArrowUp" ? -1 : 1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      interact();
      if (e.ctrlKey || e.metaKey || last) submit();
      else advanceFrom(drafts);
    } else if (e.key === "Escape") {
      e.preventDefault();
      interact();
      escape();
    }
  };

  const title = question?.question ?? t("question.title");
  const step = `${Math.min(index + 1, Math.max(questions.length, 1))} / ${Math.max(questions.length, 1)}`;
  const hasCustom = !!draft.custom.trim();
  const shown = options[active] || options.find((/** @type {any} */ option) => draft.selected.includes(option.label));
  const check = (/** @type {boolean} */ on) => html`<span class=${"q-check" + (on ? " on" : "")}><${Icon} name="check" /></span>`;
  return html`<div
    id=${mainId(main, "permission-card")}
    class="permission-card question-card"
    role="dialog"
    aria-label=${title}
    ref=${cardRef}
    tabIndex=${active < 0 ? 0 : -1}
    onMouseEnter=${interact}
    onKeyDown=${onCardKey}
  >
    <div class="q-body">
      <div class="q-head">
        <div class="q-title">
          ${question?.header ? html`<span class="q-chip">${question.header}</span>` : null}
          <span class="q-text">${title}</span>
        </div>
        <div class="q-nav">
          ${seconds !== null
            ? html`<button
                class="q-countdown"
                title=${t("question.stopCountdown")}
                aria-label=${t("question.stopCountdown")}
                onClick=${interact}
              >
                ${t("question.countdownSeconds", { seconds })}
              </button>`
            : null}
          <button class="icon-btn" disabled=${index === 0} title=${t("question.previous")} aria-label=${t("question.previous")} onClick=${goBack}>
            <${Icon} name="chevron-left" />
          </button>
          <span class="q-step">${step}</span>
          <button class="icon-btn" disabled=${last} title=${t("question.next")} aria-label=${t("question.next")} onClick=${goNext}>
            <${Icon} name="chevron-right" />
          </button>
        </div>
      </div>
      ${question
        ? html`<div class="perm-options" role=${question.multiSelect ? "group" : "listbox"} aria-label=${title}>
            ${options.map((/** @type {any} */ option, /** @type {number} */ i) => {
              const selected = draft.selected.includes(option.label);
              return html`<button
                key=${option.label}
                ref=${(/** @type {HTMLButtonElement|null} */ node) => (optionRefs.current[i] = node)}
                type="button"
                class=${"perm-option" + (selected ? " selected" : active === i ? " active" : "")}
                role=${question.multiSelect ? "checkbox" : "option"}
                aria-selected=${question.multiSelect ? undefined : selected}
                aria-checked=${question.multiSelect ? selected : undefined}
                tabIndex=${active === i || (active < 0 && i === 0) ? 0 : -1}
                onClick=${() => select(option.label)}
                onFocus=${() => setActive(i)}
                onKeyDown=${onOptionKey}
              >
                ${question.multiSelect ? check(selected) : html`<span class="num">${i + 1}.</span>`}
                <span class="label">${option.label}${option.description ? html`<span class="desc">${option.description}</span>` : null}</span>
              </button>`;
            })}
            <div
              class=${"perm-feedback-row q-custom" + (hasCustom ? " selected" : active === options.length ? " active" : "")}
              role=${question.multiSelect ? "checkbox" : undefined}
              aria-checked=${question.multiSelect ? hasCustom : undefined}
              onClick=${(/** @type {MouseEvent} */ e) => {
                if (e.target !== inputRef.current) inputRef.current?.focus();
              }}
            >
              ${question.multiSelect ? check(hasCustom) : html`<span class="num">${options.length + 1}.</span>`}
              <textarea
                ref=${inputRef}
                rows="1"
                value=${draft.custom}
                placeholder=${t("question.customPlaceholder")}
                onFocus=${() => setActive(options.length)}
                onInput=${(/** @type {any} */ e) => typeCustom(e.currentTarget.value)}
                onCompositionStart=${() => (composing.current = true)}
                onCompositionEnd=${() => (composing.current = false)}
                onKeyDown=${onCustomKey}
              ></textarea>
            </div>
          </div>`
        : html`<p class="q-empty">${t("question.noQuestions")}</p>`}
      ${shown?.preview ? html`<pre class="q-preview">${shown.preview}</pre>` : null}
    </div>
    <div class="q-foot">
      <p class="q-hint"><${Icon} name="info" /><span>${t("question.keyboardHint")}</span></p>
      <div class="confirm-actions">
        <button class="ghost-btn" onClick=${dismiss}>${t("question.dismiss")}</button>
        <button class="confirm-btn" onClick=${questions.length ? continueOrSubmit : submit}>
          ${t(last ? "question.submit" : "question.continue")}
        </button>
      </div>
    </div>
  </div>`;
}

/** @param {{ask:any,main:boolean}} props */
function PlanCard({ ask, main }) {
  const [rejecting, setRejecting] = useState(false);
  const [feedback, setFeedback] = useState("");
  const answer = (/** @type {string} */ decision, /** @type {string} [mode] */ mode) => {
    rpc("plan.response", {
      request_id: ask.request_id,
      decision,
      mode,
      feedback: feedback.trim() || undefined,
    }).catch((error) => toast(error.message, "error"));
  };
  return html`<div id=${mainId(main, "permission-card")} class="permission-card plan-approval" role="dialog" aria-label=${t("plan.approval")}>
    <div id=${mainId(main, "perm-title")} class="perm-title">${t("plan.approval")}</div>
    ${ask.plan_path ? html`<div class="q-step">${t("plan.file")}: ${ask.plan_path}</div>` : null}
    <${PlanBody} plan=${ask.plan} />
    ${rejecting
      ? html`<div class="perm-reject">
          <input
            type="text"
            autofocus
            value=${feedback}
            placeholder=${t("plan.feedback")}
            onInput=${(/** @type {any} */ e) => setFeedback(e.currentTarget.value)}
            onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
              if (e.key === "Enter" && !isComposing(e)) answer("reject");
            }}
          />
          <button class="confirm-btn" onClick=${() => answer("reject")}>${t("plan.reject")}</button>
        </div>`
      : html`<div class="confirm-actions">
          <button class="ghost-btn" onClick=${() => setRejecting(true)}>${t("plan.keepPlanning")}</button>
          <button class="ghost-btn" onClick=${() => answer("approve", "build")}>${t("plan.approveConfirm")}</button>
          <button class="confirm-btn" onClick=${() => answer("approve", "edit")}>${t("plan.approveAuto")}</button>
        </div>`}
  </div>`;
}

/** `main`：主输入框上的（辅助对话的输入框里是 false）。 @param {{view:import("./model.js").SessionView,main?:boolean}} props */
export function AskDock({ view, main = true }) {
  const ask = view.asks.value[0];
  if (!ask) return null;
  const more = view.asks.value.length - 1;
  return html`<div class="ask-dock" key=${ask.request_id}>
    ${ask.kind === "permission"
      ? html`<${PermissionCard} ask=${ask} main=${main} />`
      : ask.kind === "question"
        ? html`<${QuestionCard} ask=${ask} main=${main} />`
        : html`<${PlanCard} ask=${ask} main=${main} />`}
    ${more ? html`<div class="q-step">${t("perm.more", { count: more })}</div>` : null}
  </div>`;
}
