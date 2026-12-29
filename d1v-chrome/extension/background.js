// Service worker: keeps the native messaging connection to the D1V bridge, runs the
// tools it asks for, and serves the side panel (panel.js) and the settings page.
//
// MV3 lifetime: an open native messaging port keeps the worker alive (Chrome 105+),
// and so does an attached debugger (Chrome 118+). When the bridge is not installed
// the port closes at once; a one-minute alarm wakes the worker to try again.

import { runTool, ToolError, detachAll, sharedTabs, attachedCount, sitePattern, isShared, approvalTarget } from './tools.js';
import * as Groups from './taskgroups.js';
import * as Settings from './settings.js';

const HOST = 'ai.d1v.chrome_bridge';
const MAX_MESSAGE_BYTES = 48 * 1024 * 1024; // Chrome's limit towards the host is 64 MiB
const CHUNK_CHARS = 8 * 1024 * 1024;
// What the side panel's chat may ask the bridge (which checks the same list and only
// serves the panel's own sessions).
const CHAT_METHODS = new Set(['models', 'sessions', 'create', 'open', 'send', 'interrupt', 'approve', 'unqueue', 'promote']);
const CHAT_TIMEOUT_MS = 70000;

const state = {
  port: null,
  bridge: 'disconnected', // connected | disconnected | missing
  bridgeError: '',
  daemon: 'unknown', // connecting | connected | unavailable | unknown
  daemonDetail: '',
  connectionId: null,
  session: null, // { id, title, emoji }
  controlEnabled: true,
  pendingSites: [], // [{ origin, pattern }]
  deniedSites: [], // origins the user denied until the browser restarts
  activeCalls: new Map(), // call id -> AbortController
  activity: [], // [{ tool, origin, ok, at, ms }], oldest first
  host: null, // { version, socket, browsers } from the bridge's welcome
};

let settings = Settings.DEFAULTS;
const panels = new Set();
const chatRequests = new Map(); // id -> resolve
let nextChatId = 1;

let backoff = 1000;
let reconnectTimer = null;
let nextChunkId = 1;
const partial = new Map();

// ---------------------------------------------------------------------------
// Native messaging

function post(message) {
  if (!state.port) return;
  const text = JSON.stringify(message);
  try {
    if (text.length * 3 <= MAX_MESSAGE_BYTES || new TextEncoder().encode(text).length <= MAX_MESSAGE_BYTES) {
      state.port.postMessage(message);
      return;
    }
    // Same chunk format the bridge uses towards us.
    const pieces = [];
    for (let start = 0; start < text.length;) {
      let end = Math.min(start + CHUNK_CHARS, text.length);
      const code = text.charCodeAt(end - 1);
      if (end < text.length && code >= 0xd800 && code <= 0xdbff) end -= 1;
      pieces.push(text.slice(start, end));
      start = end;
    }
    const chunkId = nextChunkId++;
    pieces.forEach((data, index) => {
      state.port.postMessage({ type: 'chunk', chunk_id: chunkId, index, count: pieces.length, data });
    });
  } catch (error) {
    console.warn('D1V: could not send to the bridge', error);
  }
}

function reassemble(message) {
  if (message.type !== 'chunk') return message;
  const { chunk_id: id, index, count, data } = message;
  if (!partial.has(id)) {
    if (partial.size >= 8) partial.delete(partial.keys().next().value);
    partial.set(id, { pieces: new Array(count), received: 0 });
  }
  const entry = partial.get(id);
  if (entry.pieces[index] === undefined) {
    entry.pieces[index] = data;
    entry.received += 1;
  }
  if (entry.received < count) return null;
  partial.delete(id);
  try {
    return JSON.parse(entry.pieces.join(''));
  } catch (_) {
    return null;
  }
}

function connect() {
  if (state.port) return;
  clearTimeout(reconnectTimer);
  reconnectTimer = null;
  let port;
  try {
    port = chrome.runtime.connectNative(HOST);
  } catch (error) {
    state.bridge = 'missing';
    state.bridgeError = String(error.message || error);
    scheduleReconnect();
    return;
  }
  state.port = port;
  state.bridge = 'connected';
  state.bridgeError = '';
  port.onMessage.addListener((raw) => {
    const message = reassemble(raw);
    if (message) onHostMessage(message);
  });
  port.onDisconnect.addListener(() => {
    const error = chrome.runtime.lastError ? chrome.runtime.lastError.message : '';
    state.port = null;
    state.bridge = /not found|forbidden/i.test(error) ? 'missing' : 'disconnected';
    state.bridgeError = error || 'the bridge exited';
    state.daemon = 'unknown';
    abortAll('the bridge disconnected');
    for (const resolve of chatRequests.values()) resolve({ ok: false, code: 'bridge_unavailable', error: 'the bridge disconnected' });
    chatRequests.clear();
    Groups.endAll().then(changed);
    changed();
    scheduleReconnect();
  });
  post({ type: 'hello', version: chrome.runtime.getManifest().version, control: state.controlEnabled, browser: browserName(), install_id: installId });
  changed();
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  const delay = state.bridge === 'missing' ? 30000 : backoff;
  backoff = Math.min(backoff * 2, 30000);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, delay);
}

// D1V writes its new files over an unpacked extension when it is updated; Chrome only
// reads them on a reload. The first build seen is the one already running.
async function reloadIfUpdated(build) {
  const { extensionBuild } = await chrome.storage.local.get('extensionBuild');
  if (extensionBuild === build) return;
  await chrome.storage.local.set({ extensionBuild: build });
  if (extensionBuild) chrome.runtime.reload();
}

function onHostMessage(message) {
  // The chat's traffic (streamed text among it) changes nothing the status views show.
  if (message.type === 'panel_reply') {
    chatRequests.get(message.id)?.({ ok: message.ok, result: message.result, error: message.error, code: message.code });
    return;
  }
  if (message.type === 'panel_notify') {
    toPanels({ type: 'chat', method: message.method, params: message.params });
    return;
  }
  switch (message.type) {
    case 'welcome':
      backoff = 1000;
      state.host = { version: message.version, socket: message.socket || null, browsers: message.browsers || [] };
      if (message.build) reloadIfUpdated(message.build);
      break;
    case 'status':
      // A quick daemon restart can fit between two coalesced panel snapshots.
      if (message.daemon === 'connected' && state.daemon !== 'connected') state.connectionId = crypto.randomUUID();
      state.daemon = message.daemon;
      state.daemonDetail = message.detail || '';
      // Without the daemon no turn is running: nothing is being worked on.
      if (message.daemon !== 'connected') Groups.endAll().then(changed);
      break;
    case 'session':
      if (!state.session || state.session.id !== message.session_id) {
        state.session = { id: message.session_id, title: message.title || null, emoji: message.emoji || null };
      } else {
        if (message.title) state.session.title = message.title;
        if (message.emoji) state.session.emoji = message.emoji;
      }
      Groups.setSession(message.session_id, { title: message.title, emoji: message.emoji }).then(changed);
      break;
    case 'session_state':
      if (state.session && state.session.id === message.session_id) {
        if (message.title) state.session.title = message.title;
        if (message.emoji) state.session.emoji = message.emoji;
        state.session.state = message.state;
      }
      Groups.setSession(message.session_id, {
        state: message.state, title: message.title, emoji: message.emoji,
      }).then(changed);
      break;
    case 'call':
      handleCall(message);
      break;
    case 'cancel': {
      const controller = state.activeCalls.get(message.id);
      if (controller) controller.abort(message.reason);
      break;
    }
    default:
      break;
  }
  changed();
}

function chatRequest(method, params) {
  if (!CHAT_METHODS.has(method)) return Promise.resolve({ ok: false, code: 'not_allowed', error: 'this method is not available' });
  if (!state.port) return Promise.resolve({ ok: false, code: 'bridge_unavailable', error: state.bridgeError || 'the bridge is not running' });
  const id = nextChatId++;
  return new Promise((resolve) => {
    const done = (reply) => {
      clearTimeout(timer);
      chatRequests.delete(id);
      resolve(reply);
    };
    const timer = setTimeout(() => done({ ok: false, code: 'timeout', error: 'no answer in time' }), CHAT_TIMEOUT_MS);
    chatRequests.set(id, done);
    post({ type: 'panel', id, method, params: params || {} });
  });
}

function toPanels(message) {
  for (const port of panels) {
    try {
      port.postMessage(message);
    } catch (_) {
      panels.delete(port);
    }
  }
}

async function handleCall(message) {
  const started = performance.now();
  const controller = new AbortController();
  state.activeCalls.set(message.id, controller);
  if (message.session_id && (!state.session || state.session.id !== message.session_id)) {
    state.session = { id: message.session_id, title: null, emoji: null };
  }
  changed();
  let reply;
  let needsSite = null;
  try {
    if (!state.controlEnabled) {
      throw new ToolError('The user stopped agent control in Chrome. Do not retry; ask the user to press Resume in the D1V extension.');
    }
    const result = await runTool(message.tool, message.arguments || {}, {
      signal: controller.signal,
      sessionId: message.session_id || null,
      onNeedSite: addPendingSite,
      isDenied: (origin) => state.deniedSites.includes(origin),
      settings,
    });
    reply = {
      type: 'result', id: message.id, ok: true, output: String(result.output ?? ''),
      image: result.image, image_mime: result.image ? result.mime || 'image/png' : undefined, origin: result.origin,
    };
  } catch (error) {
    const known = error instanceof ToolError;
    needsSite = known ? error.needsSite || null : null;
    reply = {
      type: 'result',
      id: message.id,
      ok: false,
      output: known ? error.message : `${message.tool} failed: ${error && error.message ? error.message : error}`,
      origin: known ? error.origin : undefined,
    };
  } finally {
    state.activeCalls.delete(message.id);
    updateBadge();
  }
  reply.elapsed_ms = Math.round((performance.now() - started) * 100) / 100;
  if (!controller.signal.aborted) post(reply);
  remember({ tool: message.tool, origin: reply.origin || needsSite || null, ok: reply.ok, at: Date.now(), ms: reply.elapsed_ms });
}

function remember(entry) {
  state.activity.push(entry);
  const extra = state.activity.length - settings.activityLimit;
  if (extra > 0) state.activity.splice(0, extra);
  changed();
}

function abortAll(reason) {
  for (const controller of state.activeCalls.values()) controller.abort(reason);
  state.activeCalls.clear();
}

// ---------------------------------------------------------------------------
// Sites, control, badge

async function addPendingSite(origin, pattern) {
  if (!state.pendingSites.some((site) => site.origin === origin)) {
    state.pendingSites.push({ origin, pattern });
  }
  changed();
}

async function dropGrantedSites() {
  const kept = [];
  for (const site of state.pendingSites) {
    if (!(await chrome.permissions.contains({ origins: [site.pattern] }))) kept.push(site);
  }
  state.pendingSites = kept;
  changed();
}

function deny(origin) {
  state.pendingSites = state.pendingSites.filter((site) => site.origin !== origin);
  if (!state.deniedSites.includes(origin)) state.deniedSites.push(origin);
  changed();
}

function undeny(origin) {
  state.deniedSites = state.deniedSites.filter((other) => other !== origin);
  changed();
}

async function setControl(enabled) {
  state.controlEnabled = enabled;
  await chrome.storage.local.set({ controlEnabled: enabled });
  if (!enabled) {
    abortAll('the user stopped agent control');
    await detachAll();
    await Groups.endAll();
  }
  post({ type: 'control', enabled });
  changed();
}

function updateBadge() {
  let text = '';
  let color = '#0e7490';
  if (!state.controlEnabled) {
    text = 'OFF';
    color = '#6b7280';
  } else if (state.pendingSites.length) {
    text = '!';
    color = '#b45309';
  } else if (state.activeCalls.size) {
    text = '•';
  }
  chrome.action.setBadgeText({ text }).catch(() => {});
  chrome.action.setBadgeBackgroundColor({ color }).catch(() => {});
}

// ---------------------------------------------------------------------------
// Side panel and settings page

async function snapshot() {
  const granted = await chrome.permissions.getAll();
  const shared = await sharedTabs().catch(() => []);
  const working = await Groups.workingGroups().catch(() => []);
  const workingTab = new Map();
  for (const group of working) for (const id of group.tabIds) workingTab.set(id, group.waiting ? 'waiting' : 'working');
  return {
    bridge: state.bridge,
    bridgeError: state.bridgeError,
    daemon: state.daemon,
    daemonDetail: state.daemonDetail,
    connectionId: state.connectionId,
    session: state.session,
    controlEnabled: state.controlEnabled,
    pendingSites: state.pendingSites,
    deniedSites: state.deniedSites,
    allowedSites: (granted.origins || []).filter((origin) => /^https?:\/\//.test(origin)),
    sharedTabs: shared.map((tab) => ({
      id: tab.id, title: tab.title || '', url: tab.url || tab.pendingUrl || '', active: tab.active,
      working: workingTab.get(tab.id) || null,
    })),
    attached: attachedCount(),
    activeCalls: state.activeCalls.size,
    activity: state.activity,
    host: state.host,
  };
}

let changeTimer = null;

/**
 * Something the panel shows changed: refresh the badge, then (coalesced) persist the
 * state for a restarted worker and push it to open panels.
 */
function changed() {
  updateBadge();
  if (changeTimer) return;
  changeTimer = setTimeout(async () => {
    changeTimer = null;
    const view = await snapshot().catch(() => null);
    if (!view) return;
    await chrome.storage.session.set({
      panelState: view,
      pendingSites: state.pendingSites,
      deniedSites: state.deniedSites,
      activity: state.activity,
      session: state.session,
    }).catch(() => {});
    toPanels({ type: 'state', state: view });
  }, 50);
}

function fromOwnPage(sender) {
  // Our own pages only (side panel, settings tab); never a script running in a web page.
  return sender && sender.id === chrome.runtime.id && String(sender.url || '').startsWith(chrome.runtime.getURL(''));
}

async function onPanel(message) {
  switch (message.type) {
    case 'state':
      break;
    case 'stop':
      await setControl(false);
      break;
    case 'resume':
      await setControl(true);
      break;
    case 'reconnect':
      backoff = 1000;
      connect();
      break;
    case 'share': {
      const tab = await chrome.tabs.get(Number(message.tabId));
      await Groups.share(tab, message.sessionId || null);
      changed();
      break;
    }
    case 'tabOrigin':
      await Groups.load();
      return { sessionId: Groups.sessionOfTab(message.tabId) };
    case 'chat':
      return chatRequest(String(message.method || ''), message.params);
    case 'approvalTarget':
      return { target: await approvalTarget(message.args || {}) };
    case 'unshare':
      await Groups.unshare(Number(message.tabId));
      break;
    case 'activate': {
      const tabId = Number(message.tabId);
      if (await isShared(tabId)) {
        const tab = await chrome.tabs.update(tabId, { active: true });
        await chrome.windows.update(tab.windowId, { focused: true }).catch(() => {});
      }
      break;
    }
    case 'sitesChanged':
      await dropGrantedSites();
      break;
    case 'deny':
      deny(String(message.origin || ''));
      break;
    case 'undeny':
      undeny(String(message.origin || ''));
      break;
    case 'pattern':
      return { pattern: sitePattern(new URL(message.url)) };
    default:
      return { error: 'unknown request' };
  }
  return { state: await snapshot() };
}

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!fromOwnPage(sender)) return false;
  ready
    .then(() => onPanel(message || {}))
    .then(sendResponse, (error) => sendResponse({ error: String(error.message || error) }));
  return true;
});

chrome.runtime.onConnect.addListener((port) => {
  if (port.name !== 'panel' || !fromOwnPage(port.sender)) {
    port.disconnect();
    return;
  }
  panels.add(port);
  port.onDisconnect.addListener(() => panels.delete(port));
  port.onMessage.addListener(async (message) => {
    if (message && message.type === 'sync') {
      await ready;
      port.postMessage({ type: 'state', state: await snapshot() });
    }
  });
});

chrome.permissions.onAdded.addListener(() => dropGrantedSites());
chrome.permissions.onRemoved.addListener(() => changed());
chrome.tabs.onUpdated.addListener((tabId, info) => {
  if (panels.size && (info.title || info.url || info.groupId !== undefined || info.status === 'complete')) changed();
});
chrome.tabs.onActivated.addListener(() => panels.size && changed());
chrome.tabs.onRemoved.addListener((tabId) => {
  Groups.onTabRemoved(tabId);
  if (panels.size) changed();
});
chrome.tabGroups.onUpdated.addListener((group) => {
  Groups.onGroupUpdated(group);
  if (panels.size) changed();
});
chrome.tabGroups.onRemoved.addListener((group) => {
  Groups.onGroupRemoved(group);
  if (panels.size) changed();
});

// Tabs a shared tab opens (links with target=_blank, window.open) are shared too, and
// join the working group while the session that brought the opener in is working.
chrome.tabs.onCreated.addListener(async (tab) => {
  if (!settings.autoGroup || tab.openerTabId === undefined) return;
  await ready;
  if (await isShared(tab.openerTabId)) {
    await Groups.share(tab, Groups.sessionOfTab(tab.openerTabId)).catch(() => {});
    changed();
  }
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes.settings) {
    settings = Settings.normalize(changes.settings.newValue);
    if (state.activity.length > settings.activityLimit) {
      state.activity.splice(0, state.activity.length - settings.activityLimit);
      changed();
    }
  }
});

let installId;

// "Google Chrome", "Microsoft Edge", "Brave"…: how D1V tells connected browsers apart.
function browserName() {
  const brands = navigator.userAgentData?.brands ?? [];
  const own = brands.find((b) => b.brand !== 'Chromium' && !/not.?a.?brand/i.test(b.brand));
  return own?.brand ?? 'Chromium';
}

// New tasks start in the browser the user was last in.
chrome.windows.onFocusChanged.addListener((windowId) => {
  if (windowId !== chrome.windows.WINDOW_ID_NONE && state.port) post({ type: 'focus' });
});

// The toolbar icon opens the side panel.
function panelOnClick() {
  chrome.sidePanel?.setPanelBehavior({ openPanelOnActionClick: true }).catch(() => {});
}

async function init() {
  panelOnClick();
  settings = await Settings.load();
  const stored = await chrome.storage.local.get(['controlEnabled', 'installId']).catch(() => ({}));
  installId = stored.installId;
  if (!installId) {
    installId = crypto.randomUUID();
    await chrome.storage.local.set({ installId }).catch(() => {});
  }
  if (stored.controlEnabled === false) state.controlEnabled = false;
  // A restarted worker picks up where the previous one stopped.
  const saved = await chrome.storage.session.get(['pendingSites', 'deniedSites', 'activity', 'session']).catch(() => ({}));
  if (Array.isArray(saved.pendingSites)) state.pendingSites = saved.pendingSites;
  if (Array.isArray(saved.deniedSites)) state.deniedSites = saved.deniedSites;
  if (Array.isArray(saved.activity)) state.activity = saved.activity;
  if (saved.session && saved.session.id) state.session = saved.session;
  await Groups.load().catch(() => {});
  chrome.alarms.create('d1v-reconnect', { periodInMinutes: 1 });
  connect();
  changed();
}

// Listeners are registered synchronously so events that woke the worker are not lost.
const ready = init();

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === 'd1v-reconnect') ready.then(() => !state.port && connect());
});
chrome.runtime.onStartup.addListener(() => ready.then(connect));
chrome.runtime.onInstalled.addListener(() => ready.then(() => {
  panelOnClick();
  connect();
}));
