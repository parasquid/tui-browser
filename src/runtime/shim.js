(() => {
const wrappersByHandle = new Map();
const handlesByWrapper = new WeakMap();
const listenersByTarget = new Map();
const timerCallbacks = new Map();

const DOC_TARGET = -100;
const WIN_TARGET = -101;
const dispatchSymbol = Symbol.for("__blitz_tui_browser_internal_dispatch_event");
const fireTimerSymbol = Symbol.for("__blitz_tui_browser_internal_fire_timer");
const setReadyStateSymbol = Symbol.for("__blitz_tui_browser_internal_set_ready_state");
const setLocationSymbol = Symbol.for("__blitz_tui_browser_internal_set_location");

function domError(name, message) {
  const error = new Error(message);
  error.name = name;
  return error;
}

class Event {
  constructor(type, init = {}) {
    this.type = String(type);
    this.bubbles = Boolean(init.bubbles);
    this.cancelable = Boolean(init.cancelable);
    this.target = null;
    this.currentTarget = null;
    this.submitter = null;
    this.defaultPrevented = false;
    this._propagationStopped = false;
    this._immediateStopped = false;
  }
  preventDefault() {
    if (this.cancelable) this.defaultPrevented = true;
  }
  stopPropagation() {
    this._propagationStopped = true;
  }
  stopImmediatePropagation() {
    this._propagationStopped = true;
    this._immediateStopped = true;
  }
}

class CustomEvent extends Event {
  constructor(type, init = {}) {
    super(type, init);
    this.detail = init.detail !== undefined ? init.detail : null;
  }
}

function addTargetListener(targetKey, type, listener) {
  if (listener === null || listener === undefined) return;
  if (typeof listener !== "function") {
    throw new TypeError("Only function event listeners are supported");
  }
  let byType = listenersByTarget.get(targetKey);
  if (byType === undefined) {
    byType = new Map();
    listenersByTarget.set(targetKey, byType);
  }
  const eventType = String(type);
  let list = byType.get(eventType);
  if (list === undefined) {
    list = [];
    byType.set(eventType, list);
  }
  if (!list.includes(listener)) list.push(listener);
}

function removeTargetListener(targetKey, type, listener) {
  const list = listenersByTarget.get(targetKey)?.get(String(type));
  if (list === undefined) return;
  const idx = list.indexOf(listener);
  if (idx >= 0) list.splice(idx, 1);
}

function readClassTokens(handle) {
  const raw = Deno.core.ops.op_dom_get_attr(handle, "class");
  if (!raw) return [];
  return raw.trim().split(/\s+/).filter(Boolean);
}

function writeClassTokens(handle, tokens) {
  Deno.core.ops.op_dom_set_attr(handle, "class", tokens.join(" "));
}

function makeClassList(handle) {
  return {
    get length() { return readClassTokens(handle).length; },
    get value() { return Deno.core.ops.op_dom_get_attr(handle, "class") ?? ""; },
    set value(v) { Deno.core.ops.op_dom_set_attr(handle, "class", String(v)); },
    contains(token) { return readClassTokens(handle).includes(String(token)); },
    add(...tokens) {
      const current = readClassTokens(handle);
      let changed = false;
      for (const t of tokens) {
        const s = String(t);
        if (s && !current.includes(s)) {
          current.push(s);
          changed = true;
        }
      }
      if (changed) writeClassTokens(handle, current);
    },
    remove(...tokens) {
      const drop = new Set(tokens.map(String));
      const current = readClassTokens(handle);
      const next = current.filter((t) => !drop.has(t));
      if (next.length !== current.length) writeClassTokens(handle, next);
    },
    toggle(token, force) {
      const s = String(token);
      const present = readClassTokens(handle).includes(s);
      const shouldAdd = force === undefined ? !present : Boolean(force);
      if (shouldAdd) {
        if (!present) this.add(s);
        return true;
      }
      if (present) this.remove(s);
      return false;
    },
    replace(oldToken, newToken) {
      const oldStr = String(oldToken);
      const newStr = String(newToken);
      const current = readClassTokens(handle);
      const idx = current.indexOf(oldStr);
      if (idx < 0) return false;
      current[idx] = newStr;
      writeClassTokens(handle, [...new Set(current)]);
      return true;
    },
    toString() { return this.value; },
    [Symbol.iterator]() { return readClassTokens(handle)[Symbol.iterator](); },
  };
}

function wrapperFor(handle) {
  if (handle < 0) return null;
  let wrapper = wrappersByHandle.get(handle)?.deref();
  if (wrapper !== undefined) return wrapper;
  wrapper = {};
  handlesByWrapper.set(wrapper, handle);
  Object.defineProperties(wrapper, {
    nodeType: { value: 1, enumerable: true },
    tagName: { get() { return Deno.core.ops.op_dom_tag_name(handle); }, enumerable: true },
    nodeName: { get() { return Deno.core.ops.op_dom_tag_name(handle); }, enumerable: true },
    id: {
      get() { return Deno.core.ops.op_dom_get_attr(handle, "id") ?? ""; },
      set(v) { Deno.core.ops.op_dom_set_attr(handle, "id", String(v)); },
      enumerable: true,
    },
    className: {
      get() { return Deno.core.ops.op_dom_get_attr(handle, "class") ?? ""; },
      set(v) { Deno.core.ops.op_dom_set_attr(handle, "class", String(v)); },
      enumerable: true,
    },
    classList: {
      get() { return makeClassList(handle); },
      enumerable: true,
    },
    getAttribute: {
      value(name) {
        const v = Deno.core.ops.op_dom_get_attr(handle, String(name));
        return v === undefined ? null : v;
      },
    },
    setAttribute: {
      value(name, value) {
        const status = Deno.core.ops.op_dom_set_attr(handle, String(name), String(value));
        if (status === 1) throw domError("InvalidStateError", "The element is no longer in this document");
        if (status === 2) throw domError("InvalidCharacterError", "Invalid attribute name");
      },
    },
    removeAttribute: {
      value(name) {
        Deno.core.ops.op_dom_remove_attr(handle, String(name));
      },
    },
    hasAttribute: {
      value(name) { return Boolean(Deno.core.ops.op_dom_has_attr(handle, String(name))); },
    },
    parentNode: { get() { return wrapperFor(Deno.core.ops.op_dom_parent(handle)); } },
    parentElement: { get() { return wrapperFor(Deno.core.ops.op_dom_parent(handle)); } },
    children: {
      get() { return Deno.core.ops.op_dom_children(handle).map(wrapperFor).filter(Boolean); },
    },
    querySelector: {
      value(selector) { return wrapperFor(Deno.core.ops.op_dom_query(handle, String(selector))); },
    },
    querySelectorAll: {
      value(selector) {
        return Deno.core.ops.op_dom_query_all(handle, String(selector)).map(wrapperFor).filter(Boolean);
      },
    },
    value: {
      get() { return Deno.core.ops.op_dom_get_value(handle); },
      set(value) {
        const status = Deno.core.ops.op_dom_set_value(handle, String(value));
        if (status === 1) throw domError("InvalidStateError", "The form control is no longer in this document");
        if (status === 2) throw new TypeError("This element does not support a form value");
      },
    },
    disabled: {
      get() {
        const status = Deno.core.ops.op_dom_get_disabled(handle);
        if (status < 0) throw domError("InvalidStateError", "The form control is no longer in this document");
        return status === 1;
      },
      set(value) {
        const status = Deno.core.ops.op_dom_set_disabled(handle, Boolean(value));
        if (status === 1) throw domError("InvalidStateError", "The form control is no longer in this document");
      },
    },
    focus: {
      value() {
        const status = Deno.core.ops.op_dom_focus(handle);
        if (status === 1) throw domError("InvalidStateError", "The focus target is no longer in this document");
      },
    },
    click: {
      value() { dispatchEventForHandle(handle, "click", true, true, -1); },
    },
    textContent: {
      get() { return Deno.core.ops.op_dom_text_content(handle); },
      set(value) {
        const status = Deno.core.ops.op_dom_set_text(handle, String(value));
        if (status === 1) throw domError("InvalidStateError", "The element is no longer connected to this document");
      },
    },
    innerText: {
      get() { return Deno.core.ops.op_dom_text_content(handle); },
      set(value) {
        const status = Deno.core.ops.op_dom_set_text(handle, String(value));
        if (status === 1) throw domError("InvalidStateError", "The element is no longer connected to this document");
      },
    },
    append: {
      value(...children) {
        for (const child of children) {
          if (!handlesByWrapper.has(child) && child !== null && (typeof child === "object" || typeof child === "function")) {
            throw domError("InvalidStateError", "The appended element does not belong to this document");
          }
          const status = handlesByWrapper.has(child)
            ? Deno.core.ops.op_dom_append_node(handle, handlesByWrapper.get(child))
            : Deno.core.ops.op_dom_append_text(handle, String(child));
          if (status === 1) throw domError("InvalidStateError", "The element is no longer connected to this document");
          if (status === 2) throw domError("HierarchyRequestError", "Appending this element would create an invalid tree");
          if (status === 3) throw domError("HierarchyRequestError", "The append parent is not an element");
        }
      },
    },
    appendChild: {
      value(child) {
        wrapper.append(child);
        return child;
      },
    },
    remove: {
      value() { Deno.core.ops.op_dom_remove_node(handle); },
    },
    addEventListener: {
      value(type, listener) { addTargetListener(handle, type, listener); },
    },
    removeEventListener: {
      value(type, listener) { removeTargetListener(handle, type, listener); },
    },
    dispatchEvent: {
      value(event) {
        if (!(event instanceof Event)) throw new TypeError("Expected an Event object");
        return !dispatchEventObject(handle, event, -1);
      },
    },
    checked: {
      get() { return Boolean(Deno.core.ops.op_dom_get_checked(handle)); },
      set(v) { Deno.core.ops.op_dom_set_checked(handle, v ? 1 : 0); },
      enumerable: true,
    },
    selectedIndex: {
      get() { return Deno.core.ops.op_dom_get_selected_index(handle); },
      set(v) { Deno.core.ops.op_dom_set_selected_index(handle, Math.trunc(Number(v))); },
      enumerable: true,
    },
    readOnly: {
      get() { return Boolean(Deno.core.ops.op_dom_get_readonly(handle)); },
      set(v) { Deno.core.ops.op_dom_set_readonly(handle, v ? 1 : 0); },
      enumerable: true,
    },
    blur: {
      value() { Deno.core.ops.op_dom_blur(handle); },
    },
    open: {
      get() { return Boolean(Deno.core.ops.op_dom_has_attr(handle, "open")); },
      set(v) {
        if (v) Deno.core.ops.op_dom_set_attr(handle, "open", "");
        else Deno.core.ops.op_dom_remove_attr(handle, "open");
      },
      enumerable: true,
    },
    show: {
      value() { Deno.core.ops.op_dom_dialog_show(handle); },
    },
    showModal: {
      value() { Deno.core.ops.op_dom_dialog_show(handle); },
    },
    close: {
      value() { Deno.core.ops.op_dom_dialog_close(handle); },
    },
    showPopover: {
      value() { Deno.core.ops.op_dom_popover_action(handle, 0); },
    },
    hidePopover: {
      value() { Deno.core.ops.op_dom_popover_action(handle, 1); },
    },
    togglePopover: {
      value(force) {
        const action = force === undefined ? 2 : (force ? 0 : 1);
        return Boolean(Deno.core.ops.op_dom_popover_action(handle, action));
      },
    },
    reset: {
      value() {
        const canceled = dispatchEventForHandle(handle, "reset", true, true, -1);
        if (!canceled) {
          Deno.core.ops.op_dom_form_reset(handle);
        }
      },
    },
    requestSubmit: {
      value(submitter) {
        const submitterHandle = submitter === undefined || submitter === null
          ? -1
          : handlesByWrapper.has(submitter) ? handlesByWrapper.get(submitter) : -2;
        const status = Deno.core.ops.op_dom_validate_request_submit(handle, submitterHandle);
        if (status === 1) throw domError("InvalidStateError", "The form or submitter is no longer in this document");
        if (status === 2) throw new TypeError("requestSubmit requires a form element");
        if (status === 3) throw new TypeError("The submitter is not a supported submit button or input");
        if (status === 4) throw domError("NotFoundError", "The submitter is not associated with this form");
        dispatchEventForHandle(handle, "submit", true, true, submitterHandle);
      },
    },
  });
  wrappersByHandle.set(handle, new WeakRef(wrapper));
  return wrapper;
}

function createdElement(handle) {
  if (handle === -2) throw domError("InvalidCharacterError", "The element name is not valid");
  if (handle < 0) throw new Error("The DOM handle table is exhausted");
  return wrapperFor(handle);
}

function resolveTarget(key) {
  if (key === DOC_TARGET) return documentObject;
  if (key === WIN_TARGET) return globalThis;
  return wrapperFor(key);
}

function dispatchEventObject(targetKey, event, submitterHandle) {
  const target = resolveTarget(targetKey);
  if (target === null) {
    throw domError("InvalidStateError", "The event target is no longer in this document");
  }
  const path = [targetKey];
  if (event.bubbles) {
    if (targetKey >= 0) {
      let currentHandle = targetKey;
      while (true) {
        const parentHandle = Deno.core.ops.op_dom_parent(currentHandle);
        if (parentHandle < 0) break;
        path.push(parentHandle);
        currentHandle = parentHandle;
      }
      path.push(DOC_TARGET, WIN_TARGET);
    } else if (targetKey === DOC_TARGET) {
      path.push(WIN_TARGET);
    }
  }
  event.target = target;
  event.submitter = submitterHandle < 0 ? null : wrapperFor(submitterHandle);
  try {
    for (const key of path) {
      if (event._propagationStopped) break;
      const currentTarget = resolveTarget(key);
      event.currentTarget = currentTarget;
      const listeners = listenersByTarget.get(key)?.get(event.type);
      if (listeners === undefined) continue;
      for (const listener of [...listeners]) {
        if (event._immediateStopped) break;
        if (listeners.includes(listener)) listener.call(currentTarget, event);
      }
    }
  } finally {
    event.currentTarget = null;
  }
  return event.defaultPrevented;
}

function dispatchEventForHandle(targetKey, type, bubbles, cancelable, submitterHandle) {
  const event = new Event(type, { bubbles, cancelable });
  return dispatchEventObject(targetKey, event, submitterHandle);
}

let readyStateValue = "loading";
const cookieJar = new Map();
const locationObject = {
  href: "about:blank",
  origin: "null",
  protocol: "about:",
  host: "",
  hostname: "",
  port: "",
  pathname: "blank",
  search: "",
  hash: "",
  toString() { return this.href; },
};

const documentObject = {
  nodeType: 9,
  get readyState() { return readyStateValue; },
  get documentElement() { return wrapperFor(Deno.core.ops.op_dom_root_element(0)); },
  get head() { return wrapperFor(Deno.core.ops.op_dom_root_element(1)); },
  get body() { return wrapperFor(Deno.core.ops.op_dom_root_element(2)); },
  get title() { return Deno.core.ops.op_dom_get_title(); },
  set title(v) { Deno.core.ops.op_dom_set_title(String(v)); },
  get cookie() {
    return Array.from(cookieJar.entries()).map(([k, v]) => `${k}=${v}`).join("; ");
  },
  set cookie(raw) {
    const pair = String(raw).split(";")[0]?.trim();
    if (!pair) return;
    const eq = pair.indexOf("=");
    if (eq > 0) {
      cookieJar.set(pair.slice(0, eq).trim(), pair.slice(eq + 1).trim());
    }
  },
  get location() { return locationObject; },
  get activeElement() { return wrapperFor(Deno.core.ops.op_dom_active_element()); },
  querySelector(selector) {
    return wrapperFor(Deno.core.ops.op_dom_query(-1, String(selector)));
  },
  querySelectorAll(selector) {
    return Deno.core.ops.op_dom_query_all(-1, String(selector)).map(wrapperFor).filter(Boolean);
  },
  getElementById(id) {
    return wrapperFor(Deno.core.ops.op_dom_get_element_by_id(String(id)));
  },
  getElementsByTagName(tag) {
    return this.querySelectorAll(String(tag));
  },
  getElementsByClassName(cls) {
    const selector = String(cls).trim().split(/\s+/).filter(Boolean).map((c) => `.${c}`).join("");
    return selector ? this.querySelectorAll(selector) : [];
  },
  createElement(name) {
    return createdElement(Deno.core.ops.op_dom_create_element(String(name)));
  },
  createTextNode(text) {
    return String(text);
  },
  addEventListener(type, listener) { addTargetListener(DOC_TARGET, type, listener); },
  removeEventListener(type, listener) { removeTargetListener(DOC_TARGET, type, listener); },
  dispatchEvent(event) {
    if (!(event instanceof Event)) throw new TypeError("Expected an Event object");
    return !dispatchEventObject(DOC_TARGET, event, -1);
  },
};

function scheduleTimer(callback, delay, repeat, args) {
  if (typeof callback !== "function") {
    throw new TypeError("Timer callback must be a function");
  }
  const ms = Number.isFinite(Number(delay)) ? Math.max(0, Math.trunc(Number(delay))) : 0;
  const id = Deno.core.ops.op_page_timer_schedule(ms, repeat);
  if (id > 0) {
    timerCallbacks.set(id, { callback, args, repeat });
  }
  return id;
}

function clearTimer(id) {
  const num = Number(id);
  if (!Number.isFinite(num)) return;
  timerCallbacks.delete(num);
  Deno.core.ops.op_page_timer_clear(Math.trunc(num));
}

function fireTimer(id, stillRepeating) {
  const entry = timerCallbacks.get(id);
  if (entry === undefined) return;
  if (!stillRepeating) timerCallbacks.delete(id);
  entry.callback.apply(globalThis, entry.args);
}

function formatConsoleArgs(args) {
  return args.map((a) => {
    if (typeof a === "string") return a;
    try { return JSON.stringify(a); } catch { return String(a); }
  }).join(" ");
}

const consoleObject = {
  log(...args) { Deno.core.ops.op_console_log("log", formatConsoleArgs(args)); },
  info(...args) { Deno.core.ops.op_console_log("info", formatConsoleArgs(args)); },
  warn(...args) { Deno.core.ops.op_console_log("warn", formatConsoleArgs(args)); },
  error(...args) { Deno.core.ops.op_console_log("error", formatConsoleArgs(args)); },
  debug(...args) { Deno.core.ops.op_console_log("debug", formatConsoleArgs(args)); },
};

Object.defineProperty(documentObject, dispatchSymbol, { value: dispatchEventForHandle });
Object.defineProperty(documentObject, fireTimerSymbol, { value: fireTimer });
Object.defineProperty(documentObject, setReadyStateSymbol, {
  value(next) { readyStateValue = String(next); },
});
Object.defineProperty(documentObject, setLocationSymbol, {
  value(info) {
    Object.assign(locationObject, info);
  },
});

globalThis.Event = Event;
globalThis.CustomEvent = CustomEvent;
globalThis.document = documentObject;
globalThis.location = locationObject;
globalThis.console = consoleObject;
globalThis.navigator = { userAgent: "blitz-tui-browser/0.1" };
globalThis.window = globalThis;
globalThis.self = globalThis;
globalThis.addEventListener = (type, listener) => addTargetListener(WIN_TARGET, type, listener);
globalThis.removeEventListener = (type, listener) => removeTargetListener(WIN_TARGET, type, listener);
globalThis.dispatchEvent = (event) => {
  if (!(event instanceof Event)) throw new TypeError("Expected an Event object");
  return !dispatchEventObject(WIN_TARGET, event, -1);
};
globalThis.setTimeout = (cb, delay = 0, ...args) => scheduleTimer(cb, delay, false, args);
globalThis.setInterval = (cb, delay = 0, ...args) => scheduleTimer(cb, delay, true, args);
globalThis.clearTimeout = clearTimer;
globalThis.clearInterval = clearTimer;
})();
