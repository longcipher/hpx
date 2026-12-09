// DOM bootstrap — wires document.* and Element.prototype.* to Rust ops.
(() => {
  const core = Deno.core;

  // window === globalThis in browsers
  globalThis.window = globalThis;
  if (typeof globalThis.DOMException === "undefined") {
    globalThis.DOMException = class DOMException extends Error {
      constructor(message, name) {
        super(message);
        this.name = name || "Error";
      }
    };
  }
  const DOCUMENT_NODE = core.ops.op_dom_document_node();

  const ELEMENT_NODE = 1;
  const TEXT_NODE = 3;
  const DOCUMENT_NODE_TYPE = 9;

  // ---------------------------------------------------------------------
  // Events
  // ---------------------------------------------------------------------
  class Event {
    constructor(type, init = {}) {
      this.type = String(type);
      this.bubbles = !!init.bubbles;
      this.cancelable = !!init.cancelable;
      this.composed = !!init.composed;
      this.defaultPrevented = false;
      this._stop = false;
      this._stopImmediate = false;
      this.target = null;
      this.currentTarget = null;
      this.eventPhase = 0;
      this.timeStamp = Date.now();
    }
    preventDefault() {
      if (this.cancelable) this.defaultPrevented = true;
    }
    stopPropagation() {
      this._stop = true;
    }
    stopImmediatePropagation() {
      this._stop = true;
      this._stopImmediate = true;
    }
  }

  class MouseEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.clientX = init.clientX || 0;
      this.clientY = init.clientY || 0;
      this.screenX = init.screenX || this.clientX;
      this.screenY = init.screenY || this.clientY;
      this.button = init.button || 0;
      this.buttons = init.buttons || 0;
      this.ctrlKey = !!init.ctrlKey;
      this.shiftKey = !!init.shiftKey;
      this.altKey = !!init.altKey;
      this.metaKey = !!init.metaKey;
      this.relatedTarget = init.relatedTarget || null;
    }
  }

  class KeyboardEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.key = init.key || "";
      this.code = init.code || "";
      this.keyCode = init.keyCode || 0;
      this.which = init.which || this.keyCode;
      this.charCode = init.charCode || 0;
      this.ctrlKey = !!init.ctrlKey;
      this.shiftKey = !!init.shiftKey;
      this.altKey = !!init.altKey;
      this.metaKey = !!init.metaKey;
      this.repeat = !!init.repeat;
    }
  }

  class InputEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.data = init.data == null ? null : String(init.data);
      this.inputType = init.inputType || "";
      this.isComposing = !!init.isComposing;
    }
  }

  class EventTarget {
    constructor() {
      this._listeners = Object.create(null);
    }
    addEventListener(type, listener, options) {
      if (!listener) return;
      const key = String(type);
      const list = (this._listeners[key] ||= []);
      const capture = typeof options === "boolean" ? options : !!(options && options.capture);
      if (list.some((entry) => entry.listener === listener && entry.capture === capture)) return;
      list.push({ listener, capture, once: !!(options && options.once) });
    }
    removeEventListener(type, listener, options) {
      const key = String(type);
      const list = this._listeners[key];
      if (!list) return;
      const capture = typeof options === "boolean" ? options : !!(options && options.capture);
      this._listeners[key] = list.filter(
        (entry) => entry.listener !== listener || entry.capture !== capture,
      );
    }
    dispatchEvent(event) {
      event.target = this;
      event.currentTarget = this;
      let node = this;
      while (node) {
        event.currentTarget = node;
        const inline = node.getAttribute && node.getAttribute("on" + event.type);
        if (inline) {
          try {
            new Function("event", inline).call(node, event);
          } catch (error) {
            console.error(error);
          }
        }
        const list = node._listeners && node._listeners[event.type];
        if (list) {
          for (const entry of list.slice()) {
            if (entry.once) {
              node.removeEventListener(event.type, entry.listener, entry.capture);
            }
            if (typeof entry.listener === "function") {
              entry.listener.call(node, event);
            } else if (entry.listener && typeof entry.listener.handleEvent === "function") {
              entry.listener.handleEvent(event);
            }
            if (event._stopImmediate) break;
          }
        }
        if (event._stop || !event.bubbles) break;
        node = node.parentNode;
      }
      event.currentTarget = null;
      return !event.defaultPrevented;
    }
  }

  // ---------------------------------------------------------------------
  // Node / Element / Document
  // ---------------------------------------------------------------------
  class Node extends EventTarget {
    constructor(nodeId) {
      super();
      this._nodeId = nodeId;
    }
    get nodeType() {
      return core.ops.op_dom_get_node_type(this._nodeId);
    }
    get nodeName() {
      const type = this.nodeType;
      if (type === ELEMENT_NODE) return this.tagName;
      if (type === TEXT_NODE) return "#text";
      if (type === DOCUMENT_NODE_TYPE) return "#document";
      return "";
    }
    get parentNode() {
      const pid = core.ops.op_dom_get_parent(this._nodeId);
      return pid === -1 ? null : wrapNode(pid);
    }
    get parentElement() {
      const pid = core.ops.op_dom_get_parent(this._nodeId);
      if (pid === -1) return null;
      const n = wrapNode(pid);
      return n instanceof Element ? n : null;
    }
    get childNodes() {
      const ids = core.ops.op_dom_get_children(this._nodeId);
      return ids.map((id) => wrapNode(id));
    }
    get firstChild() {
      const id = core.ops.op_dom_get_first_child(this._nodeId);
      return id === -1 ? null : wrapNode(id);
    }
    get lastChild() {
      const id = core.ops.op_dom_get_last_child(this._nodeId);
      return id === -1 ? null : wrapNode(id);
    }
    get nextSibling() {
      const id = core.ops.op_dom_get_next_sibling(this._nodeId);
      return id === -1 ? null : wrapNode(id);
    }
    get previousSibling() {
      const id = core.ops.op_dom_get_prev_sibling(this._nodeId);
      return id === -1 ? null : wrapNode(id);
    }
    get textContent() {
      return core.ops.op_dom_get_text_content(this._nodeId);
    }
    set textContent(v) {
      core.ops.op_dom_set_text_content(this._nodeId, String(v));
    }
    appendChild(child) {
      if (child && child._nodeId != null) {
        core.ops.op_dom_append_child(this._nodeId, child._nodeId);
      }
      return child;
    }
    insertBefore(child, ref) {
      if (child && child._nodeId != null) {
        const refId = ref ? ref._nodeId : -1;
        core.ops.op_dom_insert_before(this._nodeId, child._nodeId, refId);
      }
      return child;
    }
    removeChild(child) {
      if (child && child._nodeId != null) {
        core.ops.op_dom_remove_child(this._nodeId, child._nodeId);
      }
      return child;
    }
  }

  function invalidSelector(selector) {
    return new DOMException(`'${selector}' is not a valid selector`, "SyntaxError");
  }

  function querySelector(nodeId, selector) {
    const id = core.ops.op_dom_query_selector(nodeId, String(selector));
    if (id === -2) throw invalidSelector(selector);
    return id === -1 ? null : wrapNode(id);
  }

  function querySelectorAll(nodeId, selector) {
    const ids = core.ops.op_dom_query_selector_all(nodeId, String(selector));
    if (ids.length === 1 && ids[0] === -2) throw invalidSelector(selector);
    return ids.map((id) => wrapNode(id));
  }

  class Element extends Node {
    get tagName() {
      return core.ops.op_dom_get_tag_name(this._nodeId).toUpperCase();
    }
    get localName() {
      return core.ops.op_dom_get_tag_name(this._nodeId);
    }
    get innerHTML() {
      return core.ops.op_dom_get_inner_html(this._nodeId);
    }
    set innerHTML(v) {
      core.ops.op_dom_set_inner_html(this._nodeId, String(v));
    }
    get outerHTML() {
      return core.ops.op_dom_get_outer_html(this._nodeId);
    }
    get id() {
      return this.getAttribute("id") || "";
    }
    set id(v) {
      this.setAttribute("id", String(v));
    }
    get className() {
      return this.getAttribute("class") || "";
    }
    set className(v) {
      this.setAttribute("class", String(v));
    }
    getAttribute(name) {
      const v = core.ops.op_dom_get_attribute(this._nodeId, String(name));
      return v === "" && !core.ops.op_dom_has_attribute(this._nodeId, String(name))
        ? null
        : v;
    }
    hasAttribute(name) {
      return core.ops.op_dom_has_attribute(this._nodeId, String(name));
    }
    setAttribute(name, value) {
      core.ops.op_dom_set_attribute(this._nodeId, String(name), String(value));
    }
    removeAttribute(name) {
      core.ops.op_dom_remove_attribute(this._nodeId, String(name));
    }
    querySelector(selector) {
      return querySelector(this._nodeId, selector);
    }
    querySelectorAll(selector) {
      return querySelectorAll(this._nodeId, selector);
    }
    getElementsByTagName(tag) {
      const ids = core.ops.op_dom_get_elements_by_tag_name(this._nodeId, String(tag));
      return ids.map((id) => wrapNode(id));
    }
    matches(selector) {
      const id = core.ops.op_dom_matches_selector(this._nodeId, String(selector));
      if (id === -2) throw invalidSelector(selector);
      return id === 1;
    }
    closest(selector) {
      let node = this;
      while (node) {
        if (node instanceof Element && node.matches(selector)) return node;
        node = node.parentNode;
      }
      return null;
    }
    get children() {
      const ids = core.ops.op_dom_get_child_elements(this._nodeId);
      return ids.map((id) => wrapNode(id));
    }
    get firstElementChild() {
      const children = this.children;
      return children.length > 0 ? children[0] : null;
    }
    get lastElementChild() {
      const children = this.children;
      return children.length > 0 ? children[children.length - 1] : null;
    }
    get classList() {
      const element = this;
      return {
        get length() {
          return element.className.split(/\s+/).filter(Boolean).length;
        },
        add(...names) {
          const set = new Set(element.className.split(/\s+/).filter(Boolean));
          for (const name of names) set.add(String(name));
          element.className = Array.from(set).join(" ");
        },
        remove(...names) {
          const set = new Set(element.className.split(/\s+/).filter(Boolean));
          for (const name of names) set.delete(String(name));
          element.className = Array.from(set).join(" ");
        },
        contains(name) {
          return element.className.split(/\s+/).includes(String(name));
        },
        toggle(name, force) {
          const has = this.contains(name);
          const shouldAdd = force === undefined ? !has : !!force;
          if (shouldAdd && !has) this.add(name);
          if (!shouldAdd && has) this.remove(name);
          return shouldAdd;
        },
      };
    }
    getBoundingClientRect() {
      const [x, y, width, height] = core.ops.op_dom_bounding_rect(this._nodeId);
      return {
        x,
        y,
        left: x,
        top: y,
        width,
        height,
        right: x + width,
        bottom: y + height,
      };
    }
    get offsetWidth() {
      return this.getBoundingClientRect().width;
    }
    get offsetHeight() {
      return this.getBoundingClientRect().height;
    }
    get value() {
      if (this._value !== undefined) return this._value;
      return this.getAttribute("value") || "";
    }
    set value(v) {
      this._value = String(v);
      this.setAttribute("value", this._value);
    }
    get checked() {
      if (this._checked !== undefined) return this._checked;
      return this.hasAttribute("checked");
    }
    set checked(v) {
      this._checked = !!v;
      if (this._checked) this.setAttribute("checked", "");
      else this.removeAttribute("checked");
    }
    get disabled() {
      return this.hasAttribute("disabled");
    }
    set disabled(v) {
      if (v) this.setAttribute("disabled", "");
      else this.removeAttribute("disabled");
    }
    click() {
      const event = new MouseEvent("click", {
        bubbles: true,
        cancelable: true,
        button: 0,
        buttons: 0,
      });
      this.dispatchEvent(event);
      if (!event.defaultPrevented && this.tagName === "A") {
        const href = this.getAttribute("href");
        if (href) {
          // Navigation is owned by the Rust side; expose the target so a
          // later Input/navigation pass can consume it without guessing.
          globalThis.__hpx_last_clicked_href = href;
        }
      }
    }
    focus() {
      document.activeElement = this;
      this.dispatchEvent(new Event("focus", { bubbles: false }));
      this.dispatchEvent(new Event("focusin", { bubbles: true }));
    }
    blur() {
      this.dispatchEvent(new Event("blur", { bubbles: false }));
      this.dispatchEvent(new Event("focusout", { bubbles: true }));
      if (document.activeElement === this) document.activeElement = document.body;
    }
  }

  class Location {
    get href() {
      return core.ops.op_dom_get_base_url();
    }
    set href(value) {
      core.ops.op_nav_request(String(value));
    }
    assign(value) {
      this.href = value;
    }
    replace(value) {
      this.href = value;
    }
    reload() {
      core.ops.op_nav_request(this.href);
    }
    toString() {
      return this.href;
    }
  }

  class Document extends Node {
    constructor() {
      super(DOCUMENT_NODE);
      this._activeElement = null;
    }
    get activeElement() {
      return this._activeElement || this.body;
    }
    set activeElement(element) {
      this._activeElement = element;
    }
    get documentElement() {
      const children = this.childNodes;
      for (const c of children) {
        if (c instanceof Element) return c;
      }
      return null;
    }
    get body() {
      const html = this.documentElement;
      if (!html) return null;
      for (const c of html.childNodes) {
        if (c instanceof Element && c.tagName.toLowerCase() === "body") return c;
      }
      return null;
    }
    get head() {
      return this.querySelector("head");
    }
    get readyState() {
      return "complete";
    }
    get title() {
      const title = this.querySelector("title");
      return title ? title.textContent : "";
    }
    set title(v) {
      let title = this.querySelector("title");
      if (!title) {
        title = this.createElement("title");
        (this.head || this.documentElement || this).appendChild(title);
      }
      title.textContent = String(v);
    }
    getElementById(id) {
      const nodeId = core.ops.op_dom_get_element_by_id(String(id));
      return nodeId === -1 ? null : wrapNode(nodeId);
    }
    getElementsByTagName(tag) {
      const ids = core.ops.op_dom_get_elements_by_tag_name(DOCUMENT_NODE, String(tag));
      return ids.map((id) => wrapNode(id));
    }
    getElementsByClassName(name) {
      return this.querySelectorAll("." + String(name));
    }
    createElement(tag) {
      const id = core.ops.op_dom_create_element(String(tag));
      return wrapNode(id);
    }
    createTextNode(text) {
      const id = core.ops.op_dom_create_text_node(String(text));
      return wrapNode(id);
    }
    createDocumentFragment() {
      const id = core.ops.op_dom_create_document_fragment();
      return wrapNode(id);
    }
    querySelector(selector) {
      return querySelector(this._nodeId, selector);
    }
    querySelectorAll(selector) {
      return querySelectorAll(this._nodeId, selector);
    }
    get URL() {
      return core.ops.op_dom_get_base_url();
    }
    get location() {
      return globalThis.location;
    }
  }

  class TextNode extends Node {
    get data() {
      return core.ops.op_dom_get_text_content(this._nodeId);
    }
    set data(v) {
      core.ops.op_dom_set_text_content(this._nodeId, String(v));
    }
    get nodeName() {
      return "#text";
    }
  }

  function wrapNode(nodeId) {
    const key = String(nodeId);
    const cached = nodeCache.get(key);
    if (cached) return cached;
    const type = core.ops.op_dom_get_node_type(nodeId);
    let node;
    if (type === ELEMENT_NODE) node = new Element(nodeId);
    else if (type === TEXT_NODE) node = new TextNode(nodeId);
    else if (type === DOCUMENT_NODE_TYPE) {
      node = documentInstance || new Document();
      documentInstance = node;
    } else node = new Node(nodeId);
    nodeCache.set(key, node);
    return node;
  }

  const nodeCache = new Map();
  let documentInstance = null;

  globalThis.Event = Event;
  globalThis.MouseEvent = MouseEvent;
  globalThis.KeyboardEvent = KeyboardEvent;
  globalThis.InputEvent = InputEvent;
  globalThis.EventTarget = EventTarget;
  globalThis.Node = Node;
  globalThis.Element = Element;
  globalThis.Document = Document;
  globalThis.Text = TextNode;
  documentInstance = new Document();
  globalThis.document = documentInstance;
  const locationInstance = new Location();
  Object.defineProperty(globalThis, "location", {
    configurable: true,
    get() {
      return locationInstance;
    },
    set(value) {
      locationInstance.href = value;
    },
  });
  globalThis.__hpx_wrapNode = wrapNode;
  globalThis.__hpx_dispatch = function (nodeId, type, init) {
    const node = wrapNode(nodeId);
    const event = new MouseEvent(type, init || { bubbles: true, cancelable: true });
    return node.dispatchEvent(event);
  };
  globalThis.__hpx_active_element = function () {
    const active = globalThis.document.activeElement;
    return active && active._nodeId != null ? active._nodeId : -1;
  };
  globalThis.__hpx_dispatch_key = function (nodeId, type, init) {
    const node = wrapNode(nodeId);
    return node.dispatchEvent(new KeyboardEvent(type, init || { bubbles: true, cancelable: true }));
  };
  globalThis.__hpx_insert_text = function (nodeId, text) {
    const node = wrapNode(nodeId);
    if (node && "value" in node) {
      node.value = String(node.value || "") + String(text);
      node.dispatchEvent(new InputEvent("input", { bubbles: true, data: String(text), inputType: "insertText" }));
      return true;
    }
    return false;
  };

  // Minimal getComputedStyle — reads CSS from inline <style> elements.
  globalThis.getComputedStyle = function (element) {
    if (!element || !element.tagName) return {};
    const tag = element.tagName.toLowerCase();
    const styles = {};
    const styleEls = document.getElementsByTagName("style");
    for (const styleEl of styleEls) {
      const css = styleEl.textContent || "";
      const regex = /([^{]+)\{([^}]+)\}/g;
      let match;
      while ((match = regex.exec(css)) !== null) {
        const selector = match[1].trim().toLowerCase();
        if (selector === tag) {
          const decls = match[2].split(";");
          for (const decl of decls) {
            const idx = decl.indexOf(":");
            if (idx > 0) {
              const prop = decl.substring(0, idx).trim();
              const val = decl.substring(idx + 1).trim();
              if (prop && val) styles[prop] = val;
            }
          }
        }
      }
    }
    return styles;
  };
})();
