// The chrome_* tools. Each takes the arguments the model sent and returns
// { output, image?, origin? } or throws a ToolError whose message goes back to the model.
//
// Rules enforced here, whatever the daemon decided:
// - only shared tabs (opened by the agent, or handed over by the user; see taskgroups.js);
// - only http(s) pages, never browser, extension or Web Store pages;
// - only sites the user allowed in the popup (runtime host permissions);
// - never typing into password fields.

import { activeGuides, guidePage } from './guide.js';
import { d1vPage } from './page.js';
import { sharedTabs, share, touch } from './taskgroups.js';

export { sharedTabs, isShared } from './taskgroups.js';

const BLOCKED_HOSTS = ['chromewebstore.google.com', 'chrome.google.com'];
const CONSOLE_CAP = 500;
const NETWORK_CAP = 300;
// Only the latest explicit screenshot in a session can authorize a visual guide.
const guidePictures = new Map();
async function sameGuidePatch(before, after, rect) {
  async function pixels(shot) {
    const bytes = Uint8Array.from(atob(shot.data), c => c.charCodeAt(0));
    const bitmap = await createImageBitmap(new Blob([bytes], { type: `image/${shot.format}` }));
    try {
      const canvas = new OffscreenCanvas(24, 24), ctx = canvas.getContext('2d', { willReadFrequently: true });
      ctx.drawImage(bitmap, ...rect, 0, 0, 24, 24);
      return ctx.getImageData(0, 0, 24, 24).data;
    } finally { bitmap.close(); }
  }
  const [a, b] = await Promise.all([pixels(before), pixels(after)]);
  let changed = 0;
  for (let i = 0; i < a.length; i++) if (Math.abs(a[i] - b[i]) > 20 && ++changed > a.length / 30) return false;
  return true;
}
const LEVELS = ['debug', 'log', 'info', 'warning', 'error'];

export class ToolError extends Error {
  constructor(message, extra = {}) {
    super(message);
    this.origin = extra.origin;
    this.needsSite = extra.needsSite;
  }
}

// ---------------------------------------------------------------------------
// Tabs and sites

let lastTabId = null;

/** The tab a call works on; refuses tabs the user did not share. */
async function controlledTab(tabId, sessionId) {
  const shared = await sharedTabs();
  if (tabId === undefined || tabId === null) {
    if (!shared.length) {
      throw new ToolError(
        'No tab is shared with the agent. Open one with chrome_tab_open, or ask the user to share a tab from the D1V side panel.',
      );
    }
    const tab = shared.find((t) => t.id === lastTabId) || shared.find((t) => t.active) || shared[0];
    lastTabId = tab.id;
    await touch(tab, sessionId);
    return tab;
  }
  const tab = shared.find((t) => t.id === Number(tabId));
  if (!tab) {
    throw new ToolError(
      `Tab ${tabId} is not shared with the agent (or no longer exists). Use chrome_tabs_list; the user can share a tab from the D1V side panel.`,
    );
  }
  lastTabId = tab.id;
  await touch(tab, sessionId);
  return tab;
}

/**
 * What a call that waits for approval would act on: the tab (and the element of a
 * ref), so the user sees the site before answering. Changes nothing.
 */
export async function approvalTarget(args) {
  const shared = await sharedTabs();
  const tab = args.tab_id === undefined || args.tab_id === null
    ? shared.find((t) => t.id === lastTabId) || shared.find((t) => t.active) || shared[0]
    : shared.find((t) => t.id === Number(args.tab_id));
  if (!tab) return null;
  const target = { tabId: tab.id, title: tab.title || '', url: tab.url || tab.pendingUrl || '', label: '' };
  const url = parseHttpUrl(target.url);
  if (args.ref && url && !isBlockedHost(url) && await chrome.permissions.contains({ origins: [sitePattern(url)] })) {
    const found = await page(tab.id, 'label', { ref: args.ref }).catch(() => null);
    target.label = found?.label || '';
  }
  return target;
}

function parseHttpUrl(raw) {
  let url;
  try {
    url = new URL(String(raw || ''));
  } catch (_) {
    return null;
  }
  return url.protocol === 'http:' || url.protocol === 'https:' ? url : null;
}

function isBlockedHost(url) {
  return BLOCKED_HOSTS.includes(url.hostname) &&
    (url.hostname !== 'chrome.google.com' || url.pathname.startsWith('/webstore'));
}

/** A URL the agent may open or navigate to. */
function checkTarget(raw) {
  const url = parseHttpUrl(raw);
  if (!url) {
    throw new ToolError('Only http and https URLs can be opened; D1V never opens browser, extension, file or data URLs.');
  }
  if (isBlockedHost(url)) throw new ToolError('D1V does not work on the Chrome Web Store.');
  return url.href;
}

export function sitePattern(url) {
  return `${url.protocol}//${url.hostname}/*`;
}

/** The page's origin, after checking the user allowed D1V on this site. */
async function requireSite(tab, onNeedSite, isDenied) {
  const url = parseHttpUrl(tab.url || tab.pendingUrl);
  if (!url || isBlockedHost(url)) {
    throw new ToolError(
      'D1V does not work on this page (browser pages, extension pages, local files and the Web Store are off limits). Navigate the tab to an http(s) page first.',
    );
  }
  const allowed = await chrome.permissions.contains({ origins: [sitePattern(url)] });
  if (!allowed && isDenied?.(url.origin)) {
    throw new ToolError(
      `The user declined to let D1V work on ${url.origin}. Do not ask again in this session; continue without this site or ask the user what to do.`,
      { needsSite: url.origin },
    );
  }
  if (!allowed) {
    onNeedSite?.(url.origin, sitePattern(url));
    throw new ToolError(
      `The user has not allowed D1V on ${url.origin}. Ask them to open the D1V extension and click "Allow" for this site, then retry.`,
      { needsSite: url.origin },
    );
  }
  return url.origin;
}

function waitForTab(tabId, { needLoading, timeoutMs, signal }) {
  return new Promise((resolve) => {
    let sawLoading = !needLoading;
    let loadingTimer = null;
    const finish = (note) => {
      clearTimeout(timer);
      clearTimeout(loadingTimer);
      chrome.tabs.onUpdated.removeListener(listener);
      chrome.tabs.onRemoved.removeListener(removed);
      signal?.removeEventListener('abort', aborted);
      resolve(note);
    };
    const listener = (id, info) => {
      if (id !== tabId) return;
      if (info.status === 'loading') sawLoading = true;
      if (info.status === 'complete' && sawLoading) finish(null);
    };
    const removed = (id) => id === tabId && finish('the tab was closed');
    const aborted = () => finish('cancelled');
    const timer = setTimeout(() => finish('the page was still loading'), timeoutMs);
    chrome.tabs.onUpdated.addListener(listener);
    chrome.tabs.onRemoved.addListener(removed);
    signal?.addEventListener('abort', aborted);
    if (needLoading) {
      // Same-document navigations never report "loading".
      loadingTimer = setTimeout(() => !sawLoading && finish(null), 2500);
    } else {
      chrome.tabs.get(tabId).then((tab) => tab.status === 'complete' && finish(null), () => finish('the tab was closed'));
    }
  });
}

function describeTab(tab) {
  return `[tab ${tab.id}] ${tab.title || '(untitled)'} — ${tab.url || tab.pendingUrl || ''}${tab.active ? ' (active)' : ''}`;
}

// ---------------------------------------------------------------------------
// Debugger (CDP)

const attached = new Map(); // tabId -> { console: [], network: Map, since }

export function attachedCount() {
  return attached.size;
}

function withTimeout(promise, ms, what) {
  let timer;
  return Promise.race([
    promise,
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new ToolError(`${what} timed out after ${ms / 1000} s`)), ms);
    }),
  ]).finally(() => clearTimeout(timer));
}

async function cdp(tabId, method, params = {}, ms = 15000) {
  try {
    return await withTimeout(chrome.debugger.sendCommand({ tabId }, method, params), ms, method);
  } catch (error) {
    if (error instanceof ToolError) throw error;
    throw new ToolError(`${method} failed: ${error.message || error}`);
  }
}

async function attach(tabId) {
  if (attached.has(tabId)) return attached.get(tabId);
  try {
    await chrome.debugger.attach({ tabId }, '1.3');
  } catch (error) {
    const message = String(error.message || error);
    if (!/already attached/i.test(message)) {
      throw new ToolError(`Could not attach to tab ${tabId}: ${message} (close DevTools on that tab if it is open).`);
    }
  }
  const record = { console: [], network: new Map(), since: new Date().toISOString() };
  attached.set(tabId, record);
  for (const domain of ['Runtime.enable', 'Network.enable', 'Log.enable', 'Page.enable']) {
    await cdp(tabId, domain).catch(() => {});
  }
  return record;
}

export async function detachAll() {
  const tabs = [...attached.keys()];
  attached.clear();
  await Promise.all(tabs.map((tabId) => chrome.debugger.detach({ tabId }).catch(() => {})));
}

function remember(list, entry, cap) {
  list.push(entry);
  if (list.length > cap) list.splice(0, list.length - cap);
}

function remoteValue(arg) {
  if (!arg) return '';
  if ('value' in arg) return typeof arg.value === 'string' ? arg.value : JSON.stringify(arg.value);
  return arg.description || arg.unserializableValue || arg.type;
}

chrome.debugger.onEvent.addListener((source, method, params) => {
  const record = attached.get(source.tabId);
  if (!record) return;
  const now = new Date().toISOString().slice(11, 23);
  switch (method) {
    case 'Runtime.consoleAPICalled': {
      const level = { warning: 'warning', warn: 'warning', error: 'error', assert: 'error', debug: 'debug', info: 'info' }[params.type] || 'log';
      remember(record.console, { at: now, level, text: (params.args || []).map(remoteValue).join(' ') }, CONSOLE_CAP);
      break;
    }
    case 'Runtime.exceptionThrown': {
      const details = params.exceptionDetails || {};
      const text = details.exception?.description || details.text || 'uncaught exception';
      remember(record.console, { at: now, level: 'error', text: `Uncaught ${text}` }, CONSOLE_CAP);
      break;
    }
    case 'Log.entryAdded': {
      const entry = params.entry || {};
      const level = entry.level === 'verbose' ? 'debug' : entry.level || 'info';
      remember(record.console, { at: now, level, text: `${entry.text || ''}${entry.url ? ` (${entry.url})` : ''}` }, CONSOLE_CAP);
      break;
    }
    case 'Network.requestWillBeSent': {
      const request = params.request || {};
      record.network.set(params.requestId, {
        at: now, method: request.method, url: request.url, type: params.type || '', status: null, failed: null,
      });
      if (record.network.size > NETWORK_CAP) {
        record.network.delete(record.network.keys().next().value);
      }
      break;
    }
    case 'Network.responseReceived': {
      const entry = record.network.get(params.requestId);
      if (entry) {
        entry.status = params.response?.status ?? null;
        entry.mime = params.response?.mimeType || '';
      }
      break;
    }
    case 'Network.loadingFailed': {
      const entry = record.network.get(params.requestId);
      if (entry) entry.failed = params.errorText || (params.canceled ? 'canceled' : 'failed');
      break;
    }
    default:
      break;
  }
});

chrome.debugger.onDetach.addListener((source) => {
  attached.delete(source.tabId);
});

chrome.tabs.onRemoved.addListener((tabId) => {
  attached.delete(tabId);
});

// ---------------------------------------------------------------------------
// Page scripts and input

async function page(tabId, op, args = {}) {
  let results;
  try {
    results = await withTimeout(
      chrome.scripting.executeScript({ target: { tabId }, func: d1vPage, args: [op, args], world: 'ISOLATED' }),
      20000,
      'reading the page',
    );
  } catch (error) {
    if (error instanceof ToolError) throw error;
    throw new ToolError(`Cannot run in this page: ${error.message || error}`);
  }
  const result = results && results[0] ? results[0].result : null;
  if (!result) throw new ToolError('The page did not answer (it may still be loading).');
  if (result.error) throw new ToolError(result.error);
  return result;
}

async function clickAt(tabId, x, y, button = 'left', count = 1) {
  await attach(tabId);
  // CDP runs commands of one session in order: send them together, wait once.
  const events = [cdp(tabId, 'Input.dispatchMouseEvent', { type: 'mouseMoved', x, y })];
  for (let i = 1; i <= count; i += 1) {
    events.push(cdp(tabId, 'Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button, clickCount: i }));
    events.push(cdp(tabId, 'Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button, clickCount: i }));
  }
  await Promise.all(events);
}

const KEYS = {
  enter: { key: 'Enter', code: 'Enter', keyCode: 13, text: '\r' },
  tab: { key: 'Tab', code: 'Tab', keyCode: 9 },
  escape: { key: 'Escape', code: 'Escape', keyCode: 27 },
  esc: { key: 'Escape', code: 'Escape', keyCode: 27 },
  backspace: { key: 'Backspace', code: 'Backspace', keyCode: 8 },
  delete: { key: 'Delete', code: 'Delete', keyCode: 46 },
  space: { key: ' ', code: 'Space', keyCode: 32, text: ' ' },
  arrowup: { key: 'ArrowUp', code: 'ArrowUp', keyCode: 38 },
  arrowdown: { key: 'ArrowDown', code: 'ArrowDown', keyCode: 40 },
  arrowleft: { key: 'ArrowLeft', code: 'ArrowLeft', keyCode: 37 },
  arrowright: { key: 'ArrowRight', code: 'ArrowRight', keyCode: 39 },
  up: { key: 'ArrowUp', code: 'ArrowUp', keyCode: 38 },
  down: { key: 'ArrowDown', code: 'ArrowDown', keyCode: 40 },
  left: { key: 'ArrowLeft', code: 'ArrowLeft', keyCode: 37 },
  right: { key: 'ArrowRight', code: 'ArrowRight', keyCode: 39 },
  home: { key: 'Home', code: 'Home', keyCode: 36 },
  end: { key: 'End', code: 'End', keyCode: 35 },
  pageup: { key: 'PageUp', code: 'PageUp', keyCode: 33 },
  pagedown: { key: 'PageDown', code: 'PageDown', keyCode: 34 },
};
for (let i = 1; i <= 12; i += 1) KEYS['f' + i] = { key: 'F' + i, code: 'F' + i, keyCode: 111 + i };

// On macOS, editing shortcuts sent through CDP only work as editor commands.
const MAC_COMMANDS = { a: 'selectAll', c: 'copy', x: 'cut', v: 'paste', z: 'undo' };

function keyDef(name) {
  const known = KEYS[name.toLowerCase()];
  if (known) return known;
  if ([...name].length !== 1) return null;
  if (/^[a-z]$/i.test(name)) return { key: name, code: 'Key' + name.toUpperCase(), keyCode: name.toUpperCase().charCodeAt(0), text: name };
  if (/^[0-9]$/.test(name)) return { key: name, code: 'Digit' + name, keyCode: name.charCodeAt(0), text: name };
  return { key: name, code: '', keyCode: 0, text: name };
}

async function pressKey(tabId, combo) {
  const parts = String(combo || '').split('+').map((part) => part.trim()).filter(Boolean);
  const keyName = parts.pop();
  if (!keyName) throw new ToolError('key is empty');
  let modifiers = 0;
  for (const part of parts) {
    const bit = { alt: 1, option: 1, ctrl: 2, control: 2, meta: 4, cmd: 4, command: 4, shift: 8 }[part.toLowerCase()];
    if (!bit) throw new ToolError(`Unknown modifier "${part}". Use alt, ctrl, meta or shift.`);
    modifiers |= bit;
  }
  const def = keyDef(keyName);
  if (!def) throw new ToolError(`Unknown key "${keyName}".`);
  const printable = def.text && !(modifiers & (1 | 2 | 4));
  const shifted = modifiers & 8 && /^[a-z]$/.test(def.key);
  const text = printable ? (shifted ? def.text.toUpperCase() : def.text) : undefined;
  const base = {
    // With Shift, a letter's KeyboardEvent.key is the capital letter.
    modifiers, key: shifted ? def.key.toUpperCase() : def.key, code: def.code,
    windowsVirtualKeyCode: def.keyCode, nativeVirtualKeyCode: def.keyCode,
  };
  const isMac = navigator.userAgent.includes('Mac');
  const command = isMac && modifiers === 4 ? MAC_COMMANDS[keyName.toLowerCase()] : undefined;
  await attach(tabId);
  await cdp(tabId, 'Input.dispatchKeyEvent', {
    ...base,
    type: text ? 'keyDown' : 'rawKeyDown',
    text,
    unmodifiedText: text,
    commands: command ? [command] : undefined,
  });
  await cdp(tabId, 'Input.dispatchKeyEvent', { ...base, type: 'keyUp' });
}

const PASSWORD_REFUSAL = 'D1V never types into password fields. Ask the user to type the password themselves.';

async function ensureTypingTarget(tabId, { editable = false } = {}) {
  const info = await page(tabId, 'activeInfo');
  if (info.password) throw new ToolError(PASSWORD_REFUSAL);
  if (info.frame) {
    throw new ToolError('The focus is inside a frame, where D1V cannot check for password fields. Ask the user to type there.');
  }
  if (editable && !info.editable) {
    throw new ToolError(`The focused element (${info.tag || 'none'}) does not take text. Pass the ref of a text field (chrome_find or chrome_read_page).`);
  }
  return info;
}

// ---------------------------------------------------------------------------
// Screenshots

/** Longest image side; vision models scale larger pictures down anyway. */
export const SCREENSHOT_MAX_SIDE = 1568;

/**
 * Captures the viewport at CSS-pixel size (not device pixels: a 2x display would
 * double each side for no gain), capped at SCREENSHOT_MAX_SIDE, as JPEG or WebP by
 * default. Returns { data (base64), format, width, height, cssScale, bytes }.
 */
async function screenshot(tabId, args, settings = {}) {
  const format = ['png', 'jpeg', 'webp'].includes(args.format) ? args.format : settings.screenshotFormat || 'jpeg';
  const quality = int(args.quality, settings.screenshotQuality || 80, 10, 100);
  const [metrics, ratio] = await Promise.all([
    cdp(tabId, 'Page.getLayoutMetrics'),
    cdp(tabId, 'Runtime.evaluate', { expression: 'devicePixelRatio', returnByValue: true }),
  ]);
  const dpr = Number(ratio?.result?.value) > 0 ? Number(ratio.result.value) : 1;
  const view = metrics.cssVisualViewport || metrics.cssLayoutViewport;
  const width = view.clientWidth;
  const height = view.clientHeight;
  const cssScale = Math.min(1, SCREENSHOT_MAX_SIDE / Math.max(width, height));
  const params = {
    format,
    captureBeyondViewport: false,
    optimizeForSpeed: true,
    // clip is in CSS pixels and the image comes out at clip x scale x devicePixelRatio:
    // dividing by the ratio gives one image pixel per CSS pixel.
    clip: { x: view.pageX, y: view.pageY, width, height, scale: cssScale / dpr },
  };
  if (format !== 'png') params.quality = quality;
  const shot = await cdp(tabId, 'Page.captureScreenshot', params, 20000);
  const size = imageSize(shot.data) || { width: Math.round(width * cssScale), height: Math.round(height * cssScale) };
  return {
    data: shot.data,
    format,
    width: size.width,
    height: size.height,
    cssScale: Math.round(cssScale * 1000) / 1000,
    bytes: Math.floor(shot.data.length * 3 / 4),
    pageX: view.pageX, pageY: view.pageY,
  };
}

/** Width and height from a PNG, JPEG or WebP header (base64). */
export function imageSize(base64) {
  const head = atob(base64.slice(0, 64 * 1024 - (64 * 1024) % 4));
  const byte = (i) => head.charCodeAt(i);
  const be16 = (i) => (byte(i) << 8) | byte(i + 1);
  const le16 = (i) => byte(i) | (byte(i + 1) << 8);
  if (head.startsWith('\x89PNG')) {
    return { width: (be16(16) << 16) | be16(18), height: (be16(20) << 16) | be16(22) };
  }
  if (byte(0) === 0xff && byte(1) === 0xd8) {
    let i = 2;
    while (i + 9 < head.length) {
      if (byte(i) !== 0xff) return null;
      const marker = byte(i + 1);
      if (marker >= 0xc0 && marker <= 0xcf && ![0xc4, 0xc8, 0xcc].includes(marker)) {
        return { height: be16(i + 5), width: be16(i + 7) };
      }
      i += 2 + be16(i + 2);
    }
    return null;
  }
  if (head.startsWith('RIFF') && head.slice(8, 12) === 'WEBP') {
    const kind = head.slice(12, 16);
    if (kind === 'VP8X') return { width: 1 + (le16(24) | (byte(26) << 16)), height: 1 + (le16(27) | (byte(29) << 16)) };
    if (kind === 'VP8 ') return { width: le16(26) & 0x3fff, height: le16(28) & 0x3fff };
    if (kind === 'VP8L') {
      const bits = byte(21) | (byte(22) << 8) | (byte(23) << 16) | (byte(24) << 24);
      return { width: (bits & 0x3fff) + 1, height: ((bits >> 14) & 0x3fff) + 1 };
    }
  }
  return null;
}

// ---------------------------------------------------------------------------
// The tools

function int(value, fallback, min, max) {
  const n = Number.isFinite(Number(value)) ? Math.trunc(Number(value)) : fallback;
  return Math.max(min, Math.min(max, n));
}

function sleep(ms, signal) {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms);
    signal?.addEventListener('abort', () => {
      clearTimeout(timer);
      resolve();
    }, { once: true });
  });
}

/**
 * Runs one tool. `ctx` = { signal, onNeedSite(origin, pattern) }.
 */
export async function runTool(name, args, ctx) {
  const a = args && typeof args === 'object' ? args : {};
  const site = async (tab) => {
    const origin = await requireSite(tab, ctx.onNeedSite, ctx.isDenied);
    if (activeGuides.has(tab.id)) throw new ToolError('Wait for the user to finish the active guide.');
    return origin;
  };
  switch (name) {
    case 'chrome_tabs_list': {
      const shared = await sharedTabs();
      const total = (await chrome.tabs.query({})).length;
      const lines = shared.length
        ? ['Tabs shared with the agent:', ...shared.map(describeTab)]
        : ['No tab is shared with the agent yet. Open one with chrome_tab_open.'];
      const others = total - shared.length;
      if (others > 0) {
        lines.push(`${others} other tab(s) are not shared and cannot be seen. The user can share one from the D1V side panel.`);
      }
      return { output: lines.join('\n'), origin: 'browser tab list' };
    }

    case 'chrome_tab_open': {
      const url = checkTarget(a.url);
      const win = await chrome.windows.getLastFocused({ windowTypes: ['normal'] }).catch(() => null);
      const created = await chrome.tabs.create({ url, active: !a.background, ...(win ? { windowId: win.id } : {}) });
      await share(created, ctx.sessionId);
      await touch(created, ctx.sessionId);
      lastTabId = created.id;
      const note = await waitForTab(created.id, { needLoading: false, timeoutMs: 30000, signal: ctx.signal });
      const tab = await chrome.tabs.get(created.id);
      return { output: `Opened ${describeTab(tab)}${note ? ` (${note})` : ''}`, origin: new URL(url).origin };
    }

    case 'chrome_tab_close': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      await chrome.tabs.remove(tab.id);
      return { output: `Closed tab ${tab.id}.` };
    }

    case 'chrome_tab_activate': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      await chrome.tabs.update(tab.id, { active: true });
      await chrome.windows.update(tab.windowId, { focused: true }).catch(() => {});
      return { output: `Activated ${describeTab({ ...tab, active: true })}` };
    }

    case 'chrome_navigate': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      if ((a.url ? 1 : 0) + (a.action ? 1 : 0) !== 1) throw new ToolError('Give exactly one of url or action.');
      let trigger;
      if (a.url) {
        const url = checkTarget(a.url);
        trigger = () => chrome.tabs.update(tab.id, { url });
      } else if (a.action === 'back') {
        trigger = () => chrome.tabs.goBack(tab.id);
      } else if (a.action === 'forward') {
        trigger = () => chrome.tabs.goForward(tab.id);
      } else if (a.action === 'reload') {
        trigger = () => chrome.tabs.reload(tab.id);
      } else {
        throw new ToolError('action must be back, forward or reload.');
      }
      const waiting = waitForTab(tab.id, { needLoading: true, timeoutMs: 30000, signal: ctx.signal });
      try {
        await trigger();
      } catch (error) {
        throw new ToolError(`Navigation failed: ${error.message || error}`);
      }
      const note = await waiting;
      const after = await chrome.tabs.get(tab.id);
      const url = parseHttpUrl(after.url);
      return { output: `Tab ${after.id} is at ${after.url} — ${after.title || ''}${note ? ` (${note})` : ''}`, origin: url ? url.origin : undefined };
    }

    case 'chrome_read_page': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const result = await page(tab.id, 'snapshot', { max_chars: a.max_chars, interactive_only: !!a.interactive_only });
      return { output: `[tab ${tab.id}]\n${result.output}`, origin };
    }

    case 'chrome_get_text': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const result = await page(tab.id, 'text', { max_chars: a.max_chars });
      return { output: `[tab ${tab.id}]\n${result.output}`, origin };
    }

    case 'chrome_find': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const result = await page(tab.id, 'find', { query: a.query, limit: a.limit });
      return { output: result.output, origin };
    }

    case 'chrome_guide': {
      const byRef = typeof a.ref === 'string' && /^e[0-9]+$/.test(a.ref);
      const byRect = Array.isArray(a.rect) && a.rect.length === 4 && a.rect.every(Number.isFinite)
        && a.rect[0] >= 0 && a.rect[1] >= 0 && a.rect[2] >= 4 && a.rect[3] >= 4;
      if (!Number.isInteger(a.tab_id) || byRef === byRect || (a.ref !== undefined && !byRef) || (a.rect !== undefined && !byRect)) {
        throw new ToolError('Give a shared tab_id and exactly one current ref or screenshot rect [x,y,width,height].');
      }
      const caption = typeof a.caption === 'string' && a.caption.trim();
      const expected = typeof a.expect_text === 'string' && a.expect_text.trim();
      if (!caption || [...caption].length > 160 ||
          (a.expect_text !== undefined && (!expected || [...expected].length > 200))) {
        throw new ToolError('Give a short caption (1–160 characters) and optional expect_text (1–200).');
      }
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      let rect;
      if (byRect) {
        const ref = guidePictures.get(ctx.sessionId);
        if (!ref || ref.tabId !== tab.id || ref.url !== tab.url || Date.now() - ref.at > 60000 ||
            a.rect[0] + a.rect[2] > ref.shot.width || a.rect[1] + a.rect[3] > ref.shot.height) {
          throw new ToolError('Missing, stale or invalid screenshot rect. Take a fresh chrome_screenshot of this tab.');
        }
        await attach(tab.id);
        const shot = await screenshot(tab.id, { format: ref.shot.format, quality: ref.quality }, ctx.settings);
        if (shot.width !== ref.shot.width || shot.height !== ref.shot.height || shot.cssScale !== ref.shot.cssScale ||
            shot.pageX !== ref.shot.pageX || shot.pageY !== ref.shot.pageY || !(await sameGuidePatch(ref.shot, shot, a.rect))) {
          throw new ToolError('Screenshot target changed. Take a fresh chrome_screenshot before guiding.');
        }
        rect = a.rect.map(n => n / shot.cssScale);
      }
      const timeout = int(a.timeout_ms, 45000, 100, 60000);
      const id = crypto.randomUUID();
      const target = { tabId: tab.id };
      const cancel = () => chrome.scripting.executeScript({
        target, world: 'ISOLATED', args: [id],
        func: (id) => {
          const guide = globalThis.__d1v?.guide;
          if (guide?.id === id) guide.cancel();
        },
      }).catch(() => {});
      if (ctx.signal?.aborted) throw new ToolError('status=cancelled');
      activeGuides.set(tab.id, cancel);
      ctx.signal?.addEventListener('abort', cancel, { once: true });
      try {
        const [{ result }] = await withTimeout(chrome.scripting.executeScript({
          target, world: 'ISOLATED', func: guidePage,
          args: [{ id, ref: a.ref, rect, caption, expected, timeout, origin }],
        }), timeout + 3000, 'Waiting for the guide');
        if (!result) throw new ToolError('Guide interrupted. Read the page again.', { origin });
        if (result.error) throw new ToolError(result.error, { origin });
        const output = `status=${result.status}`;
        if (!['verified', 'clicked'].includes(result.status)) {
          throw new ToolError(output + '. Stop guiding. Do not click for the user.', { origin });
        }
        return { output, origin };
      } catch (error) {
        if (!error.origin) cancel();
        throw error;
      } finally {
        activeGuides.delete(tab.id);
        ctx.signal?.removeEventListener('abort', cancel);
      }
    }

    case 'chrome_click': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const button = ['left', 'right', 'middle'].includes(a.button) ? a.button : 'left';
      const count = a.double ? 2 : 1;
      if (a.ref) {
        const target = await page(tab.id, 'resolve', { ref: a.ref });
        await clickAt(tab.id, target.x, target.y, button, count);
        const covered = target.covered_by ? ` Note: another element (${target.covered_by}) was on top of it and may have received the click.` : '';
        return { output: `Clicked ${a.ref} "${target.label}".${covered}`, origin };
      }
      if (!Number.isFinite(Number(a.x)) || !Number.isFinite(Number(a.y))) {
        throw new ToolError('Give a ref, or both x and y.');
      }
      await clickAt(tab.id, Number(a.x), Number(a.y), button, count);
      return { output: `Clicked at ${Number(a.x)},${Number(a.y)}.`, origin };
    }

    case 'chrome_type': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const clear = a.clear !== false;
      if (a.ref && typeof a.text === 'string' && a.text.length) {
        const choice = await page(tab.id, 'selectOption', { ref: a.ref, text: a.text });
        if (choice.selected) {
          return { output: `Selected "${choice.label}" (value "${choice.value}") using synthetic input/change events. Read the page to verify.`, origin };
        }
      }
      if (a.ref) {
        let focus = await page(tab.id, 'focus', { ref: a.ref, clear });
        if (focus.password) throw new ToolError(PASSWORD_REFUSAL);
        if (!focus.focused) {
          const target = await page(tab.id, 'resolve', { ref: a.ref });
          await clickAt(tab.id, target.x, target.y);
          focus = await page(tab.id, 'focus', { clear });
          if (focus.password) throw new ToolError(PASSWORD_REFUSAL);
        }
      } else if (clear) {
        const focus = await page(tab.id, 'focus', { clear: true });
        if (focus.password) throw new ToolError(PASSWORD_REFUSAL);
      }
      // Check again right before typing: the page may have moved the focus.
      await ensureTypingTarget(tab.id, { editable: !!a.text });
      await attach(tab.id);
      const text = String(a.text ?? '');
      if (text) await cdp(tab.id, 'Input.insertText', { text });
      if (a.submit) await pressKey(tab.id, 'Enter');
      return { output: `Typed ${text.length} character(s)${a.ref ? ` into ${a.ref}` : ''}${a.submit ? ' and pressed Enter' : ''}.`, origin };
    }

    case 'chrome_press_key': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const key = String(a.key || '');
      const lastPart = key.split('+').pop() || '';
      const def = keyDef(lastPart.trim());
      if (def && def.text && def.text !== '\r') await ensureTypingTarget(tab.id);
      await pressKey(tab.id, key);
      return { output: `Pressed ${key}.`, origin };
    }

    case 'chrome_scroll': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const result = await page(tab.id, 'scroll', { ref: a.ref, dx: a.dx, dy: a.dy, to: a.to });
      return { output: result.output, origin };
    }

    case 'chrome_screenshot': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      await attach(tab.id);
      const shot = await screenshot(tab.id, a, ctx.settings);
      guidePictures.set(ctx.sessionId, { tabId: tab.id, url: tab.url, at: Date.now(), shot,
        quality: int(a.quality, ctx.settings?.screenshotQuality || 80, 10, 100) });
      const saved = guidePictures.get(ctx.sessionId);
      setTimeout(() => { if (guidePictures.get(ctx.sessionId) === saved) guidePictures.delete(ctx.sessionId); }, 60000);
      const kb = Math.round(shot.bytes / 1024);
      return {
        output: `Screenshot of ${describeTab(tab)}: ${shot.width}x${shot.height} ${shot.format.toUpperCase()}, ${kb} KB. ` +
          (shot.cssScale === 1
            ? 'One image pixel is one CSS pixel, so image coordinates work as chrome_click x,y.'
            : `Scaled to ${shot.cssScale} of CSS size: divide image coordinates by ${shot.cssScale} for chrome_click x,y.`),
        image: shot.data,
        mime: `image/${shot.format}`,
        origin,
      };
    }

    case 'chrome_console_messages': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const fresh = !attached.has(tab.id);
      const record = await attach(tab.id);
      const min = LEVELS.indexOf(a.level || 'debug');
      const limit = int(a.limit, 100, 1, 500);
      const picked = record.console.filter((entry) => LEVELS.indexOf(entry.level) >= Math.max(0, min)).slice(-limit);
      if (a.clear) record.console.length = 0;
      const head = fresh
        ? 'D1V just started listening on this tab; earlier messages were not captured. Reload or repeat the action, then ask again.'
        : `Console messages since ${record.since}:`;
      const body = picked.map((entry) => `${entry.at} [${entry.level}] ${entry.text}`).join('\n');
      return { output: body ? `${head}\n${body}` : `${head}\n(none)`, origin };
    }

    case 'chrome_network_requests': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const fresh = !attached.has(tab.id);
      const record = await attach(tab.id);
      const limit = int(a.limit, 100, 1, 300);
      const needle = a.url_contains ? String(a.url_contains) : '';
      const picked = [...record.network.values()]
        .filter((entry) => !needle || (entry.url || '').includes(needle))
        .filter((entry) => !a.failed_only || entry.failed || (entry.status && entry.status >= 400))
        .slice(-limit);
      if (a.clear) record.network.clear();
      const head = fresh
        ? 'D1V just started listening on this tab; earlier requests were not captured. Reload or repeat the action, then ask again.'
        : `Network requests since ${record.since}:`;
      const body = picked
        .map((entry) => `${entry.at} ${entry.method} ${entry.failed ? `FAILED (${entry.failed})` : entry.status ?? '…'} ${entry.type} ${entry.url}`)
        .join('\n');
      return { output: body ? `${head}\n${body}` : `${head}\n(none)`, origin };
    }

    case 'chrome_evaluate': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const expression = String(a.expression || '');
      if (!expression.trim()) throw new ToolError('expression is empty');
      await attach(tab.id);
      const reply = await cdp(tab.id, 'Runtime.evaluate', {
        expression, returnByValue: true, awaitPromise: true, userGesture: true, timeout: 20000,
      }, 25000);
      if (reply.exceptionDetails) {
        const details = reply.exceptionDetails;
        throw new ToolError(`Uncaught ${details.exception?.description || details.text}`, { origin });
      }
      const value = reply.result || {};
      let text;
      if (value.type === 'undefined') text = 'undefined';
      else if ('value' in value) text = typeof value.value === 'string' ? value.value : JSON.stringify(value.value, null, 2);
      else text = value.description || value.unserializableValue || value.type;
      if (text.length > 50000) text = text.slice(0, 50000) + `\n[truncated: ${text.length} characters in total]`;
      return { output: text, origin };
    }

    case 'chrome_wait_for': {
      const tab = await controlledTab(a.tab_id, ctx.sessionId);
      const origin = await site(tab);
      const timeout = int(a.timeout_ms, 10000, 100, 60000);
      const started = Date.now();
      if (!a.selector && !a.text) {
        const note = await waitForTab(tab.id, { needLoading: false, timeoutMs: timeout, signal: ctx.signal });
        if (note) throw new ToolError(`Still waiting after ${timeout} ms: ${note}.`, { origin });
        return { output: `The page finished loading after ${Date.now() - started} ms.`, origin };
      }
      while (!ctx.signal?.aborted) {
        const result = await page(tab.id, 'wait', { selector: a.selector, text: a.text }).catch((error) => {
          if (/invalid selector/.test(error.message)) throw error;
          return { found: false };
        });
        if (result.found) return { output: `Found after ${Date.now() - started} ms.`, origin };
        if (Date.now() - started >= timeout) break;
        await sleep(250, ctx.signal);
      }
      throw new ToolError(`Not found within ${timeout} ms.`, { origin });
    }

    case 'chrome_batch': {
      const actions = Array.isArray(a.actions) ? a.actions : [];
      if (!actions.length) throw new ToolError('actions is empty');
      if (actions.length > BATCH_MAX) throw new ToolError(`At most ${BATCH_MAX} actions per batch.`);
      const stopOnError = a.stop_on_error !== false;
      const lines = [];
      const origins = new Set();
      let failed = 0;
      for (const [index, action] of actions.entries()) {
        const named = typeof action === 'string' ? [action] : Array.isArray(action) ? action : null;
        const typing = named?.length === 2;
        const tool = named ? (typing ? 'chrome_type' : 'chrome_click') : String(action?.tool || '');
        const label = `${index + 1}. ${tool}`;
        if (ctx.signal?.aborted) break;
        if (!BATCHABLE.has(tool)) {
          throw new ToolError(`${label}: not allowed in a batch (allowed: ${[...BATCHABLE].join(', ')}).`);
        }
        try {
          let args = action.arguments || {};
          if (named) {
            if (!named.length || named.length > 2 || typeof named[0] !== 'string' || !named[0].trim() ||
                (typing && !['string', 'number'].includes(typeof named[1]))) {
              throw new ToolError('Expected a control name, [name], or [name, text].');
            }
            const tab = await controlledTab(a.tab_id, ctx.sessionId);
            origins.add(await site(tab));
            const { ref } = await page(tab.id, 'namedControl', { label: named[0], typing });
            if (ctx.signal?.aborted) break;
            args = { tab_id: tab.id, ref, ...(typing ? { text: String(named[1]) } : {}) };
          } else if (a.tab_id !== undefined) {
            args = { tab_id: a.tab_id, ...args };
          }
          const result = await runTool(tool, args, ctx);
          if (result.origin) origins.add(result.origin);
          lines.push(`${label}: ok\n${result.output}`);
        } catch (error) {
          failed += 1;
          if (error.origin) origins.add(error.origin);
          lines.push(`${label}: FAILED: ${error.message || error}`);
          if (stopOnError) {
            if (index + 1 < actions.length) lines.push(`(stopped: ${actions.length - index - 1} action(s) not run)`);
            break;
          }
        }
      }
      const origin = origins.size === 1 ? [...origins][0] : origins.size ? [...origins].join(', ') : undefined;
      if (failed && stopOnError) throw new ToolError(lines.join('\n\n'), { origin });
      return { output: lines.join('\n\n'), origin };
    }

    default:
      throw new ToolError(`Unknown tool ${name}.`);
  }
}

const BATCH_MAX = 20;
/** Page tools a batch may run; tab management and screenshots stay separate calls. */
const BATCHABLE = new Set([
  'chrome_navigate', 'chrome_read_page', 'chrome_get_text', 'chrome_find', 'chrome_click', 'chrome_type',
  'chrome_press_key', 'chrome_scroll', 'chrome_wait_for', 'chrome_evaluate', 'chrome_console_messages',
  'chrome_network_requests',
]);
