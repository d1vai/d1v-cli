// Service worker: keeps the native messaging connection to the D1V bridge, runs the
// tools it asks for, and answers the popup.
//
// MV3 lifetime: an open native messaging port keeps the worker alive (Chrome 105+),
// and so does an attached debugger (Chrome 118+). When the bridge is not installed
// the port closes at once; a one-minute alarm wakes the worker to try again.

import { runTool, ToolError, detachAll, sharedTabs, addToGroup, attachedCount, sitePattern } from './tools.js';

const HOST = 'ai.d1v.chrome_bridge';
const MAX_MESSAGE_BYTES = 48 * 1024 * 1024; // Chrome's limit towards the host is 64 MiB
const CHUNK_CHARS = 8 * 1024 * 1024;

const state = {
  port: null,
  bridge: 'disconnected', // connected | disconnected | missing
  bridgeError: '',
  daemon: 'unknown', // connecting | connected | unavailable | unknown
  daemonDetail: '',
  session: null, // { id, title }
  controlEnabled: true,
  pendingSites: [], // [{ origin, pattern }]
  activeCalls: new Map(), // call id -> AbortController
  lastTool: null,
};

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
    updateBadge();
    scheduleReconnect();
  });
  post({ type: 'hello', version: chrome.runtime.getManifest().version, control: state.controlEnabled });
  updateBadge();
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

function onHostMessage(message) {
  switch (message.type) {
    case 'welcome':
      backoff = 1000;
      break;
    case 'status':
      state.daemon = message.daemon;
      state.daemonDetail = message.detail || '';
      break;
    case 'session':
      if (!state.session || state.session.id !== message.session_id) {
        state.session = { id: message.session_id, title: message.title || null };
      } else if (message.title) {
        state.session.title = message.title;
      }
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
  updateBadge();
}

async function handleCall(message) {
  const controller = new AbortController();
  state.activeCalls.set(message.id, controller);
  state.lastTool = { tool: message.tool, at: Date.now() };
  if (message.session_id && (!state.session || state.session.id !== message.session_id)) {
    state.session = { id: message.session_id, title: null };
  }
  updateBadge();
  let reply;
  try {
    if (!state.controlEnabled) {
      throw new ToolError('The user stopped agent control in Chrome. Do not retry; ask the user to press Resume in the D1V extension.');
    }
    const result = await runTool(message.tool, message.arguments || {}, {
      signal: controller.signal,
      onNeedSite: addPendingSite,
    });
    reply = { type: 'result', id: message.id, ok: true, output: String(result.output ?? ''), image: result.image, origin: result.origin };
  } catch (error) {
    const known = error instanceof ToolError;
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
  if (!controller.signal.aborted) post(reply);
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
    await chrome.storage.session.set({ pendingSites: state.pendingSites }).catch(() => {});
  }
  updateBadge();
}

async function dropGrantedSites() {
  const kept = [];
  for (const site of state.pendingSites) {
    if (!(await chrome.permissions.contains({ origins: [site.pattern] }))) kept.push(site);
  }
  state.pendingSites = kept;
  await chrome.storage.session.set({ pendingSites: kept }).catch(() => {});
  updateBadge();
}

async function setControl(enabled) {
  state.controlEnabled = enabled;
  await chrome.storage.local.set({ controlEnabled: enabled });
  if (!enabled) {
    abortAll('the user stopped agent control');
    await detachAll();
  }
  post({ type: 'control', enabled });
  updateBadge();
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
// Popup

async function snapshot() {
  const granted = await chrome.permissions.getAll();
  const shared = await sharedTabs().catch(() => []);
  return {
    bridge: state.bridge,
    bridgeError: state.bridgeError,
    daemon: state.daemon,
    daemonDetail: state.daemonDetail,
    session: state.session,
    controlEnabled: state.controlEnabled,
    pendingSites: state.pendingSites,
    allowedSites: (granted.origins || []).filter((origin) => /^https?:\/\//.test(origin)),
    sharedTabIds: shared.map((tab) => tab.id),
    attached: attachedCount(),
    activeCalls: state.activeCalls.size,
    lastTool: state.lastTool,
  };
}

async function onPopup(message) {
  switch (message.type) {
    case 'state':
      return snapshot();
    case 'stop':
      await setControl(false);
      return snapshot();
    case 'resume':
      await setControl(true);
      return snapshot();
    case 'reconnect':
      backoff = 1000;
      connect();
      return snapshot();
    case 'share': {
      const tab = await chrome.tabs.get(Number(message.tabId));
      await addToGroup(tab);
      return snapshot();
    }
    case 'sitesChanged':
      await dropGrantedSites();
      return snapshot();
    case 'pattern':
      return { pattern: sitePattern(new URL(message.url)) };
    default:
      return { error: 'unknown request' };
  }
}

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  // Only our own pages (the popup); never content running in a tab.
  if (sender.id !== chrome.runtime.id || sender.tab || !String(sender.url || '').startsWith(chrome.runtime.getURL(''))) {
    return false;
  }
  onPopup(message || {}).then(sendResponse, (error) => sendResponse({ error: String(error.message || error) }));
  return true;
});

chrome.permissions.onAdded.addListener(() => dropGrantedSites());
chrome.permissions.onRemoved.addListener(() => updateBadge());

async function init() {
  const stored = await chrome.storage.local.get('controlEnabled').catch(() => ({}));
  if (stored.controlEnabled === false) state.controlEnabled = false;
  const session = await chrome.storage.session.get('pendingSites').catch(() => ({}));
  if (Array.isArray(session.pendingSites)) state.pendingSites = session.pendingSites;
  chrome.alarms.create('d1v-reconnect', { periodInMinutes: 1 });
  connect();
  updateBadge();
}

// Listeners are registered synchronously so events that woke the worker are not lost.
const ready = init();

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === 'd1v-reconnect') ready.then(() => !state.port && connect());
});
chrome.runtime.onStartup.addListener(() => ready.then(connect));
chrome.runtime.onInstalled.addListener(() => ready.then(connect));
