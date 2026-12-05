// NoCode Gen UI 页内运行时（内联进沙箱文档 <head>，先于模型写的片段运行）。
// 行为对齐原版 desktop/src/renderer/src/plugin-sandbox/genUi.ts 与 genUiTweakRuntime.js；
// 握手与内建方法捕获改自 skills/visualize/assets/standalone-host-bridge.js。
// 宿主一侧见 web/src/chat/genui.js。iframe 是 sandbox="allow-scripts" 的不透明源：
// 碰不到宿主的 DOM、Tauri IPC 和 /api，只能经这里建立的 MessagePort 发请求。
(() => {
  "use strict";
  const apply = Reflect.apply;
  const getDescriptor = Object.getOwnPropertyDescriptor;
  const defineProperty = Object.defineProperty;
  const freeze = Object.freeze;
  const hasOwn = Object.hasOwn;
  const isArray = Array.isArray;
  const stringify = JSON.stringify;
  const parse = JSON.parse;
  const clone = globalThis.structuredClone;
  const encoder = new TextEncoder();
  const encode = TextEncoder.prototype.encode;
  const byteLength = (text) => apply(encode, encoder, [text]).length;
  const PromiseCtor = Promise;
  const CustomEventCtor = CustomEvent;
  const dispatchEvent = EventTarget.prototype.dispatchEvent;
  const stopImmediatePropagation = Event.prototype.stopImmediatePropagation;
  const preventDefault = Event.prototype.preventDefault;
  const composedPath = Event.prototype.composedPath;
  const getAttribute = Element.prototype.getAttribute;
  const hasAttribute = Element.prototype.hasAttribute;
  const AnchorElement = HTMLAnchorElement;
  const root = document.documentElement;
  const parentWindow = globalThis.parent;
  const navigatorObject = globalThis.navigator;

  const getter = (prototype, property) => {
    const get = getDescriptor(prototype, property)?.get;
    if (get == null) throw new Error(`Missing ${property} getter`);
    return get;
  };
  const getMessageData = getter(MessageEvent.prototype, "data");
  const getMessagePorts = getter(MessageEvent.prototype, "ports");
  const getMessageSource = getter(MessageEvent.prototype, "source");
  const addPortListener = MessagePort.prototype.addEventListener;
  const postPortMessage = MessagePort.prototype.postMessage;
  const startPort = MessagePort.prototype.start;
  const userActivationGetter = getDescriptor(Navigator.prototype, "userActivation")?.get;
  const isActiveGetter =
    globalThis.UserActivation == null
      ? undefined
      : getDescriptor(globalThis.UserActivation.prototype, "isActive")?.get;

  const emit = (type, detail) => {
    try {
      apply(dispatchEvent, globalThis, [new CustomEventCtor(type, { detail })]);
    } catch (error) {
      globalThis.reportError?.(error);
    }
  };
  const reportError = (error) => emit("zcode:error", String(error?.message ?? error));

  // ---- 用户激活：一次真实手势只给一个请求用（对应原版宿主的 consumeUserGesture） ----
  let gesture = 0;
  let consumedGesture = 0;
  const countGesture = (event) => {
    if (event.isTrusted) gesture += 1;
  };
  // 只数手势的开始：一次点击会依次触发 pointerdown / mousedown / click，不能算成三次
  for (const type of ["pointerdown", "keydown"]) {
    globalThis.addEventListener(type, countGesture, { capture: true });
  }
  const consumeActivation = () => {
    if (userActivationGetter == null || isActiveGetter == null) return false;
    let active = false;
    try {
      active = apply(isActiveGetter, apply(userActivationGetter, navigatorObject, []), []) === true;
    } catch {
      return false;
    }
    if (!active || gesture === consumedGesture) return false;
    consumedGesture = gesture;
    return true;
  };

  // ---- 初始数据（服务端拼文档时写入，`<` 已转义） ----
  const initialElement = document.getElementById("nocode-gen-ui-initial");
  let initial = {};
  try {
    initial = parse(initialElement?.textContent ?? "{}") ?? {};
  } catch {
    initial = {};
  }
  initialElement?.remove();
  let state = initial.state ?? null;
  let annotation = null;

  // ---- 根不滚动：iframe 总和内容一样高，滚动交给宿主（对话或放大视图） ----
  // WKWebView 里 iframe 根的滚动条不受 scrollbar-width / ::-webkit-scrollbar 控制，一出现就占 8px、
  // 画成一道白条。加载时 iframe 只有初始高度，根会短暂溢出，宿主拉高后滚动条消失，WebKit 却不按
  // 新宽度重排，白条留在右边。所以在片段解析前就让根永远不出滚动条
  root.style.setProperty("overflow", "hidden", "important");

  // ---- 与宿主的端口 ----
  /** @type {MessagePort | null} */
  let port = null;
  const outbox = [];
  let nextRequestId = 0;
  const pending = new Map();
  const post = (message) => {
    if (port == null) {
      outbox.push(message);
      return;
    }
    try {
      apply(postPortMessage, port, [message]);
    } catch (error) {
      reportError(error);
    }
  };
  const request = (method, params, activation = false) =>
    new PromiseCtor((resolve, reject) => {
      const id = ++nextRequestId;
      pending.set(id, { resolve, reject });
      post({ type: "request", id, method, params, activation });
    });

  const globals = () => ({
    widgetState: state === null ? null : clone(state),
    theme: root.dataset.theme,
    visualizationAnnotation: annotation,
  });
  const applyContext = (context) => {
    if (context == null || typeof context !== "object") return;
    if (hasOwn(context, "state")) {
      const next = context.state;
      state = next != null && typeof next === "object" && !isArray(next) ? next : null;
    }
    if (context.theme === "dark" || context.theme === "light") {
      root.dataset.theme = context.theme;
      root.style.colorScheme = context.theme;
    }
    for (const group of [context.tokens, context.styles]) {
      if (group == null || typeof group !== "object") continue;
      for (const name of Object.keys(group)) {
        const value = group[name];
        if (name.startsWith("--") && typeof value === "string") {
          root.style.setProperty(name, value);
        }
      }
    }
    if (hasOwn(context, "annotation")) annotation = context.annotation ?? null;
    emit("zcode:set_globals", { globals: globals() });
  };

  const onHostMessage = (event) => {
    const data = apply(getMessageData, event, []);
    if (data == null || typeof data !== "object") return;
    if (data.type === "context") {
      applyContext(data);
    } else if (data.type === "response" && typeof data.id === "number") {
      const entry = pending.get(data.id);
      if (entry == null) return;
      pending.delete(data.id);
      if (data.ok === true) {
        entry.resolve(data.result ?? {});
      } else {
        entry.reject(new Error(typeof data.error === "string" ? data.error : "Request failed"));
      }
    }
  };

  // 捕获阶段、最先注册：只收一次来自父窗口、带一个端口的握手，片段拿不到这个端口
  globalThis.addEventListener(
    "message",
    (event) => {
      const data = apply(getMessageData, event, []);
      const ports = apply(getMessagePorts, event, []);
      const source = apply(getMessageSource, event, []);
      if (
        port != null ||
        source !== parentWindow ||
        data == null ||
        typeof data !== "object" ||
        data.type !== "nocode-gen-ui-connect" ||
        !isArray(ports) ||
        ports.length !== 1
      ) {
        return;
      }
      apply(stopImmediatePropagation, event, []);
      const next = ports[0];
      try {
        apply(addPortListener, next, ["message", onHostMessage]);
        apply(startPort, next, []);
      } catch {
        return;
      }
      port = next;
      post({ type: "ready" });
      for (const message of outbox.splice(0)) post(message);
      if (document.readyState === "loading") {
        document.addEventListener("DOMContentLoaded", observeContentSize, { once: true });
      } else {
        observeContentSize();
      }
    },
    { capture: true },
  );
  try {
    parentWindow.postMessage({ type: "nocode-gen-ui-hello" }, "*");
  } catch {
    // 没有父窗口（直接打开）时没有宿主能力
  }

  // ---- 高度：只读实际内容，不把宿主视口变化反馈成内容增高（原版 observeContentSize） ----
  function observeContentSize() {
    const body = document.body;
    if (body == null) return;
    const range = document.createRange();
    let previous;
    let frame;
    let roots = new Set();
    const report = () => {
      frame = undefined;
      const style = getComputedStyle(body);
      const top = parseFloat(style.paddingTop) || 0;
      const bottom = parseFloat(style.paddingBottom) || 0;
      const contentTop = body.getBoundingClientRect().top + top;
      const children = [...roots];
      let extent = 0;
      if (children.length === 0) {
        range.selectNodeContents(body);
        extent = range.getBoundingClientRect().height;
      } else if (children.length === 1) {
        const child = children[0];
        const rect = child.getBoundingClientRect();
        extent = Math.max(child.scrollHeight, rect.height) + Math.max(0, rect.top - contentTop);
      } else {
        for (const child of children) {
          extent = Math.max(extent, child.getBoundingClientRect().bottom - contentTop);
        }
      }
      const next = { height: extent + top + bottom, width: innerWidth, viewport: innerHeight };
      const last = previous;
      previous = next;
      // vh / 百分比高度会随宿主视口等量增长，这种变化不再上报
      if (
        last &&
        next.width === last.width &&
        next.height - last.height === next.viewport - last.viewport
      ) {
        return;
      }
      post({ type: "size", width: next.width, height: Math.ceil(next.height) });
    };
    const schedule = () => {
      frame ??= requestAnimationFrame(report);
    };
    const sizes = new ResizeObserver(schedule);
    const refreshRoots = () => {
      const next = new Set(
        [...body.children].filter(
          (child) =>
            child.tagName !== "SCRIPT" &&
            child.tagName !== "STYLE" &&
            child.getAttribute("role") !== "tooltip",
        ),
      );
      for (const child of roots) if (!next.has(child)) sizes.unobserve(child);
      for (const child of next) if (!roots.has(child)) sizes.observe(child);
      roots = next;
      schedule();
    };
    sizes.observe(body);
    refreshRoots();
    const children = new MutationObserver(refreshRoots);
    children.observe(body, { childList: true });
    globalThis.addEventListener("resize", schedule);
    globalThis.addEventListener(
      "pagehide",
      () => {
        sizes.disconnect();
        children.disconnect();
        globalThis.removeEventListener("resize", schedule);
        if (frame !== undefined) cancelAnimationFrame(frame);
      },
      { once: true },
    );
  }

  // ---- 状态校验（与原版 genUiWidgetStateSchema 一致） ----
  const serializeJson = (value) =>
    stringify(value, (_key, item) => {
      if (
        typeof item === "undefined" ||
        typeof item === "function" ||
        typeof item === "symbol" ||
        typeof item === "bigint" ||
        (typeof item === "number" && !Number.isFinite(item))
      ) {
        throw new TypeError("Widget state must contain JSON values only");
      }
      return item;
    });
  const parseWidgetState = (value) => {
    if (value == null || typeof value !== "object" || isArray(value)) {
      throw new TypeError("Widget state must be a JSON object");
    }
    for (const key of Object.keys(value)) {
      if (key !== "modelContent" && key !== "privateContent") {
        throw new TypeError(`Widget state has an unsupported field: ${key}`);
      }
    }
    const serialized = serializeJson({
      modelContent: value.modelContent === undefined ? null : value.modelContent,
      privateContent: value.privateContent === undefined ? null : value.privateContent,
    });
    if (byteLength(serialized) > 16 * 1024) {
      throw new TypeError("Widget state must be a JSON object of at most 16 KiB");
    }
    return parse(serialized);
  };

  // ---- window.zcode（冻结，片段改不了） ----
  let saves = PromiseCtor.resolve();
  const api = freeze({
    get widgetState() {
      return state === null ? null : clone(state);
    },
    get theme() {
      return root.dataset.theme;
    },
    async setWidgetState(value) {
      const next = parseWidgetState(typeof value === "function" ? value(api.widgetState) : value);
      const save = saves
        .catch(() => undefined)
        .then(() => request("state", { state: next }));
      saves = save;
      // 宿主落盘后先推送新状态（唯一的状态投影），再确认这次保存
      await save;
    },
    async sendFollowUpMessage(value) {
      const activation = consumeActivation();
      if (value == null || typeof value !== "object" || isArray(value)) {
        throw new TypeError("sendFollowUpMessage expects { prompt, title? }");
      }
      for (const key of Object.keys(value)) {
        if (key !== "prompt" && key !== "title") {
          throw new TypeError(`sendFollowUpMessage has an unsupported field: ${key}`);
        }
      }
      const prompt = typeof value.prompt === "string" ? value.prompt.trim() : "";
      if (prompt.length === 0 || prompt.length > 64 * 1024) {
        throw new TypeError("sendFollowUpMessage needs a non-empty prompt of at most 64 KiB");
      }
      if (value.title !== undefined && (typeof value.title !== "string" || value.title.length > 250)) {
        throw new TypeError("sendFollowUpMessage title must be a string of at most 250 characters");
      }
      await saves.catch(() => undefined);
      await request(
        "follow-up",
        value.title === undefined ? { prompt } : { prompt, title: value.title },
        activation,
      );
    },
    async openExternal(value) {
      const activation = consumeActivation();
      if (
        value == null ||
        typeof value !== "object" ||
        isArray(value) ||
        Object.keys(value).some((key) => key !== "href") ||
        typeof value.href !== "string"
      ) {
        throw new TypeError("openExternal expects { href }");
      }
      await request("open-external", { href: value.href }, activation);
    },
  });
  defineProperty(globalThis, "zcode", {
    value: api,
    writable: false,
    configurable: false,
    enumerable: true,
  });

  // ---- 链接：外链经宿主打开；#锚点让宿主滚动对话；合成点击和下载不借用手势 ----
  const openAnchor = (event) => {
    if (event.defaultPrevented || (event.button !== 0 && event.button !== 1)) return;
    const anchor = apply(composedPath, event, []).find((node) => node instanceof AnchorElement);
    if (anchor == null) return;
    const href = (apply(getAttribute, anchor, ["href"]) ?? "").trim();
    if (href.length === 0) return;
    if (href.startsWith("#")) {
      if (!event.isTrusted || event.type !== "click") return;
      let id;
      try {
        id = decodeURIComponent(href.slice(1));
      } catch {
        return;
      }
      const target = id.length === 0 ? root : document.getElementById(id);
      if (target == null) return;
      apply(preventDefault, event, []);
      // 页面的根不滚动，由宿主滚动对话（内联）或放大视图
      post({ type: "scroll-to", top: target.getBoundingClientRect().top + globalThis.scrollY });
      return;
    }
    apply(preventDefault, event, []);
    if (!event.isTrusted || apply(hasAttribute, anchor, ["download"])) return;
    api.openExternal({ href }).catch(reportError);
  };
  globalThis.addEventListener("click", openAnchor);
  globalThis.addEventListener("auxclick", openAnchor);

  // 本帧的跨文档导航一律取消（外链只走上面的宿主通道）
  const navigationApi = globalThis.navigation;
  if (navigationApi != null && typeof navigationApi.addEventListener === "function") {
    navigationApi.addEventListener("navigate", (event) => {
      if (!event.hashChange && event.cancelable) apply(preventDefault, event, []);
    });
  }

  // ---- hover / Escape：iframe 里的事件到不了宿主 DOM，只传展示事件 ----
  root.addEventListener("pointerenter", () => post({ type: "presentation", hovered: true }));
  root.addEventListener("pointerleave", () => post({ type: "presentation", hovered: false }));
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !event.defaultPrevented) {
      post({ type: "presentation", escape: true });
    }
  });

  // ---- Tweak：对象绑定助手（原版 genUiTweakRuntime.js），控件面板由宿主渲染 ----
  installTweakRuntime((message) => request("tweak", message));

  function installTweakRuntime(callTool) {
    const panels = new Map();
    const targetIds = new WeakMap();
    let nextPanelId = 0;
    let nextTargetId = 0;
    let stopped = false;
    let command = null;
    let previews = new Map();

    const send = (message) =>
      PromiseCtor.resolve()
        .then(() => callTool(message))
        .catch(() => null);
    const liveTarget = (panel) => {
      const target = panel.target.deref();
      return target?.isConnected && target.ownerDocument === document ? target : null;
    };

    function owners() {
      const result = new Map();
      for (const panel of panels.values()) {
        const target = liveTarget(panel);
        if (target != null && panel.accepted != null) {
          result.set(target, panel);
        }
      }
      return result;
    }

    function isValue(control, value) {
      switch (control.type) {
        case "range":
          return Number.isFinite(value) && value >= control.min && value <= control.max;
        case "color":
          return (
            typeof value === "string" &&
            /^#(?:[\da-f]{3}|[\da-f]{4}|[\da-f]{6}|[\da-f]{8})$/i.test(value)
          );
        case "toggle":
          return typeof value === "boolean";
        case "select":
          return (
            typeof value === "string" && control.options.some((option) => option.value === value)
          );
        default:
          return false;
      }
    }

    function setValue(binding, value) {
      if (liveTarget(binding.panel) == null) {
        return;
      }
      try {
        if (binding.object[binding.property] === value) {
          return;
        }
        binding.object[binding.property] = value;
        binding.panel.onChange?.();
      } catch (error) {
        globalThis.reportError?.(error);
      }
    }

    function syncPreviews() {
      const desired = new Map();
      const activeOwners = owners();
      for (const change of command?.changes ?? []) {
        const panel = panels.get(change.registrationId);
        if (
          panel == null ||
          panel.targetId !== change.targetId ||
          activeOwners.get(liveTarget(panel)) !== panel
        ) {
          continue;
        }
        // 状态推送可能早于更新确认：保留已接受的预览，不重新取被编辑的值
        if (panel.inFlight) {
          for (const [binding, value] of previews) {
            if (binding.panel === panel) {
              desired.set(binding, value);
            }
          }
          continue;
        }
        for (const edit of change.annotationControlChanges) {
          const binding = panel.bindings.get(edit.callback);
          const control = panel.accepted.find((candidate) => candidate.callback === edit.callback);
          if (
            binding != null &&
            control != null &&
            edit.previousValue === control.currentValue &&
            edit.value !== control.currentValue &&
            isValue(control, edit.value)
          ) {
            desired.set(binding, edit.value);
          }
        }
      }
      const previous = previews;
      previews = desired;
      for (const [binding] of previous) {
        if (previews !== desired) {
          return;
        }
        if (!desired.has(binding)) {
          setValue(binding, binding.control.currentValue);
        }
      }
      for (const [binding, value] of desired) {
        // onChange 可能同步地销毁面板或注册新面板
        if (previews !== desired) {
          return;
        }
        if (previous.get(binding) !== value) {
          setValue(binding, value);
        }
      }
    }

    function targetSnapshot(panel) {
      const target = liveTarget(panel);
      if (target == null) {
        throw new TypeError("Tweak container is unavailable");
      }
      const parts = [];
      for (
        let element = target;
        element != null && parts.length < 12;
        element = element.parentElement
      ) {
        const id = element.id && globalThis.CSS?.escape?.(element.id);
        if (id && id.length < 256) {
          parts.unshift(`#${id}`);
          break;
        }
        let index = 1;
        for (
          let sibling = element.previousElementSibling;
          sibling != null;
          sibling = sibling.previousElementSibling
        ) {
          if (sibling.localName === element.localName) {
            index += 1;
          }
        }
        parts.unshift(`${element.localName}:nth-of-type(${index})`);
      }
      const label = [
        target.getAttribute("aria-label"),
        target.getAttribute("title"),
        target.id,
        target.localName,
      ]
        .map((value) =>
          value
            ?.replace(
              // oxlint-disable-next-line no-control-regex -- 与宿主元数据的边界一致
              /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/gu,
              " ",
            )
            .replace(/\s+/g, " ")
            .trim(),
        )
        .find((value) => value);
      const { x, y, width, height } = target.getBoundingClientRect();
      return {
        id: panel.targetId,
        label: label.slice(0, 80),
        selector: parts.join(" > ").slice(0, 1024),
        tagName: target.localName.toLowerCase(),
        rect: { x, y, width, height },
      };
    }

    function dispose(panel) {
      if (panel.disposed) {
        return;
      }
      panel.disposed = true;
      if (panels.delete(panel.id)) {
        syncPreviews();
        void panel.pending.then(() => send({ type: "dispose", registrationId: panel.id }));
      }
      panel.bindings.clear();
      panel.controls = [];
      panel.accepted = null;
    }

    function queue(panel, control, target) {
      panel.pending = panel.pending.then(async () => {
        if (panel.disposed || stopped) {
          return;
        }
        if (liveTarget(panel) == null) {
          dispose(panel);
          return;
        }
        // 被拒绝的绑定不能混进已经排队的新增
        const type = panel.accepted == null ? "register" : "update";
        panel.inFlight = true;
        const result = await send({
          type,
          registrationId: panel.id,
          annotationControls: {
            controlsMode: "replace",
            controls: [...(panel.accepted ?? []), control],
          },
          targets: [target],
        });
        panel.inFlight = false;
        if (panel.disposed) {
          return;
        }
        if (isArray(result?.annotationControls?.controls)) {
          panel.accepted = result.annotationControls.controls;
        } else {
          panel.controls = panel.controls.filter(
            (candidate) => candidate.callback !== control.callback,
          );
          panel.bindings.delete(control.callback);
          if (type === "register") {
            dispose(panel);
            return;
          }
        }
        syncPreviews();
      });
    }

    // 对象绑定与沙箱通道；控件 UI 全由宿主负责
    const Tweak = class Tweak {
      #panel;
      #disposed = false;

      constructor({ container, onChange }) {
        if (!this.supported) {
          return;
        }
        if (!(container instanceof Element) || container.ownerDocument !== document) {
          throw new TypeError("Tweak needs a component element as its container");
        }
        let targetId = targetIds.get(container);
        if (targetId == null) {
          targetId = String(++nextTargetId);
          targetIds.set(container, targetId);
        }
        this.#panel = {
          id: `tweak-${++nextPanelId}`,
          targetId,
          target: new WeakRef(container),
          onChange,
          bindings: new Map(),
          nextControlId: 0,
          controls: [],
          accepted: null,
          pending: PromiseCtor.resolve(),
          inFlight: false,
          disposed: false,
        };
      }

      get supported() {
        return callTool != null && !stopped;
      }

      addSlider(object, property, { min, max, step = 1, unit, label, reference } = {}) {
        return this.#bind(object, property, {
          type: "range",
          label: unit ? `${label ?? property} (${unit})` : (label ?? property),
          reference,
          currentValue: object[property],
          min,
          max,
          step,
        });
      }

      addColorPicker(object, property, { label = property, reference } = {}) {
        return this.#bind(object, property, {
          type: "color",
          label,
          reference,
          currentValue: object[property],
        });
      }

      addToggle(object, property, { label = property, reference } = {}) {
        return this.#bind(object, property, {
          type: "toggle",
          label,
          reference,
          currentValue: object[property],
        });
      }

      addSelect(object, property, { options, label = property, reference }) {
        return this.#bind(object, property, {
          type: "select",
          label,
          reference,
          currentValue: object[property],
          options: options.map((option) =>
            typeof option === "string"
              ? { label: option, value: option }
              : { label: option.label, value: option.value },
          ),
        });
      }

      dispose() {
        this.#disposed = true;
        if (this.#panel != null) {
          dispose(this.#panel);
        }
      }

      #bind(object, property, definition) {
        const panel = this.#panel;
        if (this.#disposed || panel?.disposed) {
          throw new Error("Tweak has been disposed");
        }
        if (!this.supported) {
          return this;
        }
        if (!isValue(definition, definition.currentValue)) {
          throw new TypeError("Tweak bindings require a valid current value");
        }
        if (panel.controls.length >= 12 || (!panels.has(panel.id) && panels.size >= 64)) {
          throw new RangeError("Too many Tweak controls");
        }
        const callback = `${panel.id}-${++panel.nextControlId}`;
        const payload = stringify({
          controlsMode: "replace",
          controls: [...panel.controls, { ...definition, callback }],
        });
        if (payload.length > 16_384) {
          throw new RangeError("Tweak controls exceed the maximum size");
        }
        const annotationControls = parse(payload);
        const control = annotationControls.controls.at(-1);
        const target = targetSnapshot(panel);
        panel.controls = annotationControls.controls;
        panel.bindings.set(callback, { panel, object, property, control });
        panels.set(panel.id, panel);
        queue(panel, control, target);
        return this;
      }
    };
    // 与原版一样是普通全局属性：片段自己声明同名变量时不至于整段脚本报错
    globalThis.Tweak = Tweak;

    function onGlobals(event) {
      const detail = event.detail?.globals;
      if (detail == null || !hasOwn(detail, "visualizationAnnotation")) {
        return;
      }
      const next = detail.visualizationAnnotation;
      if (
        next != null &&
        (typeof next.active !== "boolean" ||
          !isArray(next.changes) ||
          next.changes.length > 1024 ||
          next.changes.some(
            (change) =>
              change == null ||
              typeof change.registrationId !== "string" ||
              typeof change.targetId !== "string" ||
              !isArray(change.annotationControlChanges) ||
              change.annotationControlChanges.length > 12 ||
              change.annotationControlChanges.some(
                (edit) => edit == null || typeof edit.callback !== "string",
              ),
          ))
      ) {
        return;
      }
      command = next;
      syncPreviews();
    }

    function close() {
      command = { ...command, active: false };
      void send({ type: "escape" });
    }

    function onPointerEvent(event) {
      if (!command?.active || event.button !== 0 || event.defaultPrevented) {
        return;
      }
      const activeOwners = owners();
      for (const target of event.composedPath()) {
        const panel = activeOwners.get(target);
        if (panel != null) {
          if (event.type === "click") {
            void send({ type: "select", registrationId: panel.id, targetId: panel.targetId });
          }
          event.preventDefault();
          event.stopImmediatePropagation();
          return;
        }
      }
      if (event.type === "click") {
        close();
      }
    }

    function onKeyDown(event) {
      if (!command?.active || event.key !== "Escape" || event.defaultPrevented || event.isComposing) {
        return;
      }
      event.preventDefault();
      close();
    }

    function onPageHide(event) {
      if (!event.isTrusted) {
        return;
      }
      stopped = true;
      command = null;
      syncPreviews();
      for (const panel of panels.values()) {
        dispose(panel);
      }
      observer.disconnect();
      globalThis.removeEventListener("zcode:set_globals", onGlobals);
      globalThis.removeEventListener("pointerdown", onPointerEvent, true);
      globalThis.removeEventListener("mousedown", onPointerEvent, true);
      globalThis.removeEventListener("click", onPointerEvent, true);
      globalThis.removeEventListener("keydown", onKeyDown);
      globalThis.removeEventListener("pagehide", onPageHide);
    }

    const observer = new MutationObserver(() => {
      for (const panel of panels.values()) {
        if (liveTarget(panel) == null) {
          if (command?.active && command.selection?.registrationId === panel.id) {
            close();
          }
          dispose(panel);
        }
      }
    });
    observer.observe(document, { childList: true, subtree: true });
    globalThis.addEventListener("zcode:set_globals", onGlobals);
    globalThis.addEventListener("pointerdown", onPointerEvent, true);
    globalThis.addEventListener("mousedown", onPointerEvent, true);
    globalThis.addEventListener("click", onPointerEvent, true);
    globalThis.addEventListener("keydown", onKeyDown);
    globalThis.addEventListener("pagehide", onPageHide);
  }

  document.currentScript?.remove();
})();
