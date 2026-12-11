// The chrome_* tools. Each takes the arguments the model sent and returns
// { output, image?, origin? } or throws a ToolError whose message goes back to the model.
//
// Rules enforced here, whatever the daemon decided:
// - only tabs in a "D1V" tab group (opened by the agent, or handed over by the user);
// - only http(s) pages, never browser, extension or Web Store pages;
// - only sites the user allowed in the popup (runtime host permissions);
// - never typing into password fields.

import { d1vPage } from './page.js';

export const GROUP_TITLE = 'D1V';
const BLOCKED_HOSTS = ['chromewebstore.google.com', 'chrome.google.com'];
const CONSOLE_CAP = 500;
const NETWORK_CAP = 300;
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

export async function sharedGroupIds() {
  const groups = await chrome.tabGroups.query({ title: GROUP_TITLE });
  return groups.map((group) => group.id);
}

export async function sharedTabs() {
  const ids = await sharedGroupIds();
  if (!ids.length) return [];
  const tabs = await chrome.tabs.query({});
  return tabs.filter((tab) => ids.includes(tab.groupId));
}

export async function addToGroup(tab) {
  const groups = await chrome.tabGroups.query({ title: GROUP_TITLE, windowId: tab.windowId });
  if (groups.length) {
    await chrome.tabs.group({ groupId: groups[0].id, tabIds: [tab.id] });
  } else {
    const groupId = await chrome.tabs.group({ tabIds: [tab.id], createProperties: { windowId: tab.windowId } });
    await chrome.tabGroups.update(groupId, { title: GROUP_TITLE, color: 'cyan' });
  }
}

/** The tab a call works on; refuses tabs the user did not share. */
async function controlledTab(tabId) {
  const shared = await sharedTabs();
  if (tabId === undefined || tabId === null) {
    if (!shared.length) {
      throw new ToolError(
        'No tab is shared with the agent. Open one with chrome_tab_open, or ask the user to drag a tab into the "D1V" tab group.',
      );
    }
    const tab = shared.find((t) => t.id === lastTabId) || shared.find((t) => t.active) || shared[0];
    lastTabId = tab.id;
    return tab;
  }
  const tab = shared.find((t) => t.id === Number(tabId));
  if (!tab) {
    throw new ToolError(
      `Tab ${tabId} is not shared with the agent (or no longer exists). Use chrome_tabs_list; the user can share a tab by dragging it into the "D1V" tab group.`,
    );
  }
  lastTabId = tab.id;
  return tab;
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
async function requireSite(tab, onNeedSite) {
  const url = parseHttpUrl(tab.url || tab.pendingUrl);
  if (!url || isBlockedHost(url)) {
    throw new ToolError(
      'D1V does not work on this page (browser pages, extension pages, local files and the Web Store are off limits). Navigate the tab to an http(s) page first.',
    );
  }
  const allowed = await chrome.permissions.contains({ origins: [sitePattern(url)] });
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
  await cdp(tabId, 'Input.dispatchMouseEvent', { type: 'mouseMoved', x, y });
  for (let i = 1; i <= count; i += 1) {
    await cdp(tabId, 'Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button, clickCount: i });
    await cdp(tabId, 'Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button, clickCount: i });
  }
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
  const text = printable ? (modifiers & 8 ? def.text.toUpperCase() : def.text) : undefined;
  const base = {
    modifiers, key: def.key, code: def.code,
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

async function ensureTypingTarget(tabId) {
  const info = await page(tabId, 'activeInfo');
  if (info.password) throw new ToolError(PASSWORD_REFUSAL);
  if (info.frame) {
    throw new ToolError('The focus is inside a frame, where D1V cannot check for password fields. Ask the user to type there.');
  }
  return info;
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
  const site = (tab) => requireSite(tab, ctx.onNeedSite);
  switch (name) {
    case 'chrome_tabs_list': {
      const shared = await sharedTabs();
      const total = (await chrome.tabs.query({})).length;
      const lines = shared.length
        ? ['Tabs shared with the agent:', ...shared.map(describeTab)]
        : ['No tab is shared with the agent yet. Open one with chrome_tab_open.'];
      const others = total - shared.length;
      if (others > 0) {
        lines.push(`${others} other tab(s) are not shared and cannot be seen. The user can share one by dragging it into the "D1V" tab group.`);
      }
      return { output: lines.join('\n'), origin: 'browser tab list' };
    }

    case 'chrome_tab_open': {
      const url = checkTarget(a.url);
      const win = await chrome.windows.getLastFocused({ windowTypes: ['normal'] }).catch(() => null);
      const created = await chrome.tabs.create({ url, active: !a.background, ...(win ? { windowId: win.id } : {}) });
      await addToGroup(created);
      lastTabId = created.id;
      const note = await waitForTab(created.id, { needLoading: false, timeoutMs: 30000, signal: ctx.signal });
      const tab = await chrome.tabs.get(created.id);
      return { output: `Opened ${describeTab(tab)}${note ? ` (${note})` : ''}`, origin: new URL(url).origin };
    }

    case 'chrome_tab_close': {
      const tab = await controlledTab(a.tab_id);
      await chrome.tabs.remove(tab.id);
      return { output: `Closed tab ${tab.id}.` };
    }

    case 'chrome_tab_activate': {
      const tab = await controlledTab(a.tab_id);
      await chrome.tabs.update(tab.id, { active: true });
      await chrome.windows.update(tab.windowId, { focused: true }).catch(() => {});
      return { output: `Activated ${describeTab({ ...tab, active: true })}` };
    }

    case 'chrome_navigate': {
      const tab = await controlledTab(a.tab_id);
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
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      const result = await page(tab.id, 'snapshot', { max_chars: a.max_chars, interactive_only: !!a.interactive_only });
      return { output: `[tab ${tab.id}]\n${result.output}`, origin };
    }

    case 'chrome_get_text': {
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      const result = await page(tab.id, 'text', { max_chars: a.max_chars });
      return { output: `[tab ${tab.id}]\n${result.output}`, origin };
    }

    case 'chrome_find': {
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      const result = await page(tab.id, 'find', { query: a.query, limit: a.limit });
      return { output: result.output, origin };
    }

    case 'chrome_click': {
      const tab = await controlledTab(a.tab_id);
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
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      const clear = a.clear !== false;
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
      await ensureTypingTarget(tab.id);
      await attach(tab.id);
      const text = String(a.text ?? '');
      if (text) await cdp(tab.id, 'Input.insertText', { text });
      if (a.submit) await pressKey(tab.id, 'Enter');
      return { output: `Typed ${text.length} character(s)${a.ref ? ` into ${a.ref}` : ''}${a.submit ? ' and pressed Enter' : ''}.`, origin };
    }

    case 'chrome_press_key': {
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      const key = String(a.key || '');
      const lastPart = key.split('+').pop() || '';
      const def = keyDef(lastPart.trim());
      if (def && def.text && def.text !== '\r') await ensureTypingTarget(tab.id);
      await pressKey(tab.id, key);
      return { output: `Pressed ${key}.`, origin };
    }

    case 'chrome_scroll': {
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      const result = await page(tab.id, 'scroll', { ref: a.ref, dx: a.dx, dy: a.dy, to: a.to });
      return { output: result.output, origin };
    }

    case 'chrome_screenshot': {
      const tab = await controlledTab(a.tab_id);
      const origin = await site(tab);
      await attach(tab.id);
      const shot = await cdp(tab.id, 'Page.captureScreenshot', { format: 'png' }, 20000);
      return { output: `Screenshot of ${describeTab(tab)}`, image: shot.data, origin };
    }

    case 'chrome_console_messages': {
      const tab = await controlledTab(a.tab_id);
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
      const tab = await controlledTab(a.tab_id);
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
      const tab = await controlledTab(a.tab_id);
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
      const tab = await controlledTab(a.tab_id);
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

    default:
      throw new ToolError(`Unknown tool ${name}.`);
  }
}
