// Vynkor browser bridge: relays commands from the local `browser` plugin
// (through the native messaging host `dev.vynkor.browser`) to tab APIs.
// Commands: {id, op, args}. Replies: {id, ok: true, result} | {id, ok: false, error}.
"use strict";

const HOST = "dev.vynkor.browser";
const VERSION = chrome.runtime.getManifest().version;
const MAX_TEXT = 200000;
let port = null;
let retryMs = 1000;

function tabInfo(t) {
  return {
    id: t.id,
    window_id: t.windowId,
    url: t.url || t.pendingUrl || "",
    title: t.title || "",
    active: !!t.active,
    pinned: !!t.pinned,
    audible: !!t.audible,
    incognito: !!t.incognito,
  };
}

function checkUrl(url) {
  if (typeof url !== "string" || !/^https?:\/\//i.test(url)) {
    throw new Error("url must start with http:// or https://");
  }
  return url;
}

function checkTabId(args) {
  if (!Number.isInteger(args.tab_id)) throw new Error("tab_id (integer) is required");
  return args.tab_id;
}

async function resolveTab(args) {
  if (args && Number.isInteger(args.tab_id)) return chrome.tabs.get(args.tab_id);
  const [t] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  if (!t) throw new Error("no active tab");
  return t;
}

const OPS = {
  async tabs() {
    const tabs = await chrome.tabs.query({});
    // Private windows stay private.
    return { tabs: tabs.filter((t) => !t.incognito).map(tabInfo) };
  },
  async active_tab() {
    const [t] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
    return { tab: t && !t.incognito ? tabInfo(t) : null };
  },
  async open(a) {
    const t = await chrome.tabs.create({ url: checkUrl(a.url), active: !a.background });
    return { tab: tabInfo(t) };
  },
  async navigate(a) {
    const t = await resolveTab(a);
    if (t.incognito) throw new Error("incognito tabs are off limits");
    return { tab: tabInfo(await chrome.tabs.update(t.id, { url: checkUrl(a.url) })) };
  },
  async activate(a) {
    const t = await chrome.tabs.update(checkTabId(a), { active: true });
    await chrome.windows.update(t.windowId, { focused: true });
    return { tab: tabInfo(t) };
  },
  async close_tab(a) {
    const t = await chrome.tabs.get(checkTabId(a));
    if (t.incognito) throw new Error("incognito tabs are off limits");
    await chrome.tabs.remove(t.id);
    return { closed: true, tab: tabInfo(t) };
  },
  async page_text(a) {
    const t = await resolveTab(a);
    if (t.incognito) throw new Error("incognito tabs are off limits");
    const max = Math.min(Number.isInteger(a.max_chars) ? a.max_chars : 20000, MAX_TEXT);
    const [res] = await chrome.scripting.executeScript({
      target: { tabId: t.id },
      func: () => (document.body ? document.body.innerText : ""),
    });
    const text = (res && typeof res.result === "string" && res.result) || "";
    return {
      tab: tabInfo(t),
      text: text.slice(0, max),
      truncated: text.length > max,
      total_chars: text.length,
    };
  },
  async screenshot(a) {
    const t = await resolveTab(a);
    if (t.incognito) throw new Error("incognito tabs are off limits");
    if (!t.active) {
      throw new Error("only a window's visible tab can be captured; activate it first");
    }
    const url = await chrome.tabs.captureVisibleTab(t.windowId, { format: "png" });
    return { tab: tabInfo(t), png_base64: url.replace(/^data:image\/png;base64,/, "") };
  },
};

async function handle(msg) {
  const { id, op, args } = msg || {};
  const fn = Object.prototype.hasOwnProperty.call(OPS, op) ? OPS[op] : null;
  if (!fn) return { id, ok: false, error: `unknown op: ${op}` };
  try {
    return { id, ok: true, result: await fn(args || {}) };
  } catch (e) {
    return { id, ok: false, error: String((e && e.message) || e) };
  }
}

function schedule() {
  setTimeout(connect, retryMs);
  retryMs = Math.min(retryMs * 2, 60000);
}

function connect() {
  try {
    port = chrome.runtime.connectNative(HOST);
  } catch (e) {
    port = null;
    schedule();
    return;
  }
  port.onMessage.addListener(async (msg) => {
    retryMs = 1000;
    const reply = await handle(msg);
    try {
      if (port) port.postMessage(reply);
    } catch (_) {
      // Disconnected while the op ran; the plugin fails the request itself.
    }
  });
  port.onDisconnect.addListener(() => {
    port = null;
    schedule();
  });
  const ua = navigator.userAgent;
  const browser = /Firefox\//.test(ua) ? "firefox" : /Edg\//.test(ua) ? "edge" : "chromium";
  port.postMessage({ type: "hello", browser, user_agent: ua, extension_version: VERSION });
}

connect();
