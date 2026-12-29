// The side panel's chat view. It talks to the d1v daemon through the service worker
// and the bridge, which allow only a few methods and only for the panel's own chats.
//
// The view is built once and updated in parts, so typing, focus and scrolling survive
// the state updates and the streamed text.

import { panelRead } from './panel-read.js';
import { h, clean } from './dom.js';
import { markdown } from './markdown.js';
import * as i18n from './i18n.js';

const { t, plural } = i18n;

// What the bridge appends to a message for the agent; not the user's words.
const CONTEXT = /\n\n<browser-context>\n(?:(?!<browser-context>)[\s\S])*<\/browser-context>$/;
const ACTIVE = new Set(['running', 'waiting']);

const MAX_FILES = 10;
const MAX_FILE_BYTES = 10 * 1024 * 1024;
/** All files of one message: Chrome limits what one message to the worker carries. */
const MAX_TOTAL_BYTES = 30 * 1024 * 1024;
const MAC = /Mac/.test(navigator.platform);

function base64(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result).split(',')[1] || '');
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

// Stroke icons on a 24px grid.
const ICONS = {
  history: 'M3 12a9 9 0 1 0 3-6.7M3 4v4h4M12 7v5l3.5 2',
  newChat: 'M20 11.5a8 8 0 0 1-11.6 7.1L4 20l1.4-4.4A8 8 0 1 1 20 11.5M12 8.5v6M9 11.5h6',
  more: 'M5 12h.01M12 12h.01M19 12h.01',
  send: 'M12 19V5M6 11l6-6 6 6',
  stop: 'M8 8h8v8H8z',
  tab: 'M4 5h16v14H4zM4 9h16',
  close: 'M7 7l10 10M17 7L7 17',
  plus: 'M12 5v14M5 12h14',
  file: 'M7 3h7l5 5v13H7zM14 3v5h5',
};

function icon(name) {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS(ns, 'path');
  path.setAttribute('d', ICONS[name]);
  svg.append(path);
  return svg;
}

export function createChat({ ask, go, getState, allow, inTab }) {
  const models = panelRead();
  const sessionRead = panelRead();
  const history = panelRead();
  const chat = {
    sessionId: null,
    session: null,
    events: new Map(), // seq -> event
    live: '',
    inbox: [],
    hasMore: false,
    models: null, // { providers, default }
    choice: null, // { provider, model }
    sessions: null,
    tab: null, // the current tab, as far as it can be shared
    dismissed: null, // id of the tab the user removed from the message
    error: '',
    sending: false,
    answered: new Set(), // approval ids already answered here
    open: new Set(), // tool groups the user unfolded
    online: false,
    files: [], // { file, url } attached to the next message
  };

  // -------------------------------------------------------------------------
  // The skeleton

  const banner = h('div', { id: 'banner' });
  const log = h('div', { id: 'log', role: 'log', 'aria-live': 'polite' });
  const cards = h('div', { id: 'cards' });
  const queue = h('div', { id: 'queue' });
  const chip = h('div', { id: 'chip' });
  const input = h('textarea', { id: 'prompt', rows: '2' });
  const picker = h('select', { id: 'model' });
  const stopButton = h('button', { class: 'round', id: 'stop-turn', type: 'button', onclick: interrupt }, icon('stop'));
  const sendButton = h('button', { class: 'round send', id: 'send', type: 'submit' }, icon('send'));
  const tray = h('div', { id: 'files' });
  const fileInput = h('input', { id: 'file-input', type: 'file', multiple: true, hidden: true });
  const attachButton = h('button', { class: 'icon', id: 'attach', type: 'button', onclick: () => fileInput.click() }, icon('plus'));
  const form = h('form', { id: 'composer' }, chip, tray, input, fileInput,
    h('div', { class: 'row actions' }, attachButton, picker, stopButton, sendButton));
  const title = h('h1', { id: 'chat-title' });
  const newButton = h('button', { class: 'icon', id: 'new-chat', type: 'button', onclick: newChat }, icon('newChat'));
  const historyButton = h('button', { class: 'icon', id: 'open-history', type: 'button', onclick: () => go('#/history') }, icon('history'));
  const statusButton = h('button', { class: 'icon', id: 'open-status', type: 'button', onclick: () => go('#/status') }, icon('more'));
  const el = h('div', { id: 'chat' },
    h('header', {}, title, historyButton, newButton, statusButton),
    banner, log, cards, queue, form);
  el.addEventListener('dragover', (event) => {
    if (event.dataTransfer?.types.includes('Files')) event.preventDefault();
  });
  el.addEventListener('drop', (event) => take(event, event.dataTransfer));

  form.addEventListener('submit', (event) => {
    event.preventDefault();
    send(input.value);
  });
  // Pictures and files from the clipboard or dropped in; text pastes as usual.
  const take = (event, transfer) => {
    if (!transfer?.files.length) return;
    event.preventDefault();
    addFiles([...transfer.files]);
  };
  input.addEventListener('paste', (event) => take(event, event.clipboardData));
  fileInput.addEventListener('change', () => {
    addFiles([...fileInput.files]);
    fileInput.value = '';
  });
  input.addEventListener('keydown', (event) => {
    // Not while an input method is composing: Enter picks a candidate then.
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing && event.keyCode !== 229) {
      event.preventDefault();
      // While the agent works, Enter steers it; with ⌘ or Ctrl the message waits.
      send(input.value, { queue: event.metaKey || event.ctrlKey });
    }
  });
  input.addEventListener('input', () => updateComposer());
  picker.addEventListener('change', () => {
    const [provider, model] = JSON.parse(picker.value);
    chat.choice = { provider, model };
    chrome.storage.local.set({ chatModel: chat.choice }).catch(() => {});
  });

  // -------------------------------------------------------------------------
  // Requests

  async function request(method, params) {
    const reply = await ask({ type: 'chat', method, params }).catch((error) => ({ ok: false, error: String(error.message || error) }));
    if (!reply?.ok) throw Object.assign(new Error(reply?.error || 'no answer'), { code: reply?.code });
    return reply.result;
  }

  async function loadModels() {
    await models.run(() => request('models', {}), (result) => {
      chat.models = result;
      renderPicker();
      updateComposer();
    });
    renderBanner();
  }

  function disconnected() {
    chat.online = false;
    models.clear();
    sessionRead.clear();
  }

  function reset(sessionId) {
    sessionRead.clear();
    chat.sessionId = sessionId;
    chat.session = null;
    chat.events = new Map();
    chat.live = '';
    chat.inbox = [];
    chat.hasMore = false;
    chat.open = new Set();
    chat.error = '';
    chrome.storage.session.set({ chatSession: sessionId }).catch(() => {});
  }

  function merge(events) {
    for (const event of events) chat.events.set(event.seq, event);
  }

  async function load(sessionId) {
    await sessionRead.run(() => request('open', { session_id: sessionId }), (result) => {
      chat.session = result.session;
      chat.hasMore = result.has_more;
      chat.inbox = result.inbox || [];
      chat.live = result.live_text || '';
      merge(result.events);
      chooseFrom(result.session);
    }, (error) => {
      // Archived or deleted since: start over.
      if (error.code !== 'not_allowed' && !/not found|no session/i.test(error.message)) return false;
      reset(null);
      return true;
    });
    schedule();
  }

  async function open(sessionId) {
    reset(sessionId);
    schedule();
    await load(sessionId);
  }

  async function earlier() {
    const sessionId = chat.sessionId;
    const first = Math.min(...chat.events.keys());
    try {
      const result = await request('open', { session_id: sessionId, before_seq: first });
      if (chat.sessionId !== sessionId) return;
      chat.hasMore = result.has_more;
      merge(result.events);
      schedule();
    } catch (error) {
      fail(t('loadFailed', { error: error.message }));
    }
  }

  function newChat() {
    reset(null);
    chat.dismissed = null;
    schedule();
    input.focus();
  }

  async function loadSessions() {
    await history.run(() => request('sessions', {}), (result) => { chat.sessions = result.sessions; });
  }

  function addFiles(files) {
    for (const file of files) {
      const total = chat.files.reduce((sum, item) => sum + item.file.size, 0);
      if (file.size > MAX_FILE_BYTES || total + file.size > MAX_TOTAL_BYTES) fail(t('fileTooBig', { name: clean(file.name, 80) }));
      else if (chat.files.length >= MAX_FILES) fail(t('tooManyFiles'));
      else chat.files.push({ file, url: file.type.startsWith('image/') ? URL.createObjectURL(file) : null });
    }
    renderFiles();
    updateComposer();
    input.focus();
  }

  function removeFiles(items) {
    for (const item of items) if (item.url) URL.revokeObjectURL(item.url);
    chat.files = chat.files.filter((item) => !items.includes(item));
    renderFiles();
    updateComposer();
  }

  function renderFiles() {
    tray.replaceChildren(...chat.files.map((item) => h('span', { class: item.url ? 'attachment picture' : 'attachment', title: clean(item.file.name, 200) },
      item.url ? h('img', { src: item.url, alt: clean(item.file.name, 200) }) : [icon('file'), h('span', { class: 'grow', text: clean(item.file.name, 80) })],
      h('button', { class: 'icon', type: 'button', title: t('removeFile'), 'aria-label': t('removeFile'), onclick: () => removeFiles([item]) }, icon('close')))));
  }

  async function send(text, { queue: later = false } = {}) {
    const attached = [...chat.files];
    if (chat.sending || (!text.trim() && !attached.length) || !canSend()) return;
    const tab = sharing();
    // Straight from the click or key press, while Chrome still lets us ask: the agent
    // needs the site's permission to read the tab the user is sharing.
    const permission = tab && !tab.allowed && !getState().deniedSites.includes(tab.origin)
      ? chrome.permissions.request({ origins: [tab.pattern] }).catch(() => false)
      : null;
    chat.sending = true;
    chat.error = '';
    updateComposer();
    renderBanner();
    try {
      if (permission && await permission) {
        tab.allowed = true;
        await ask({ type: 'sitesChanged' });
      }
      if (!chat.sessionId) {
        // Started on a tab another session brought in, the chat keeps its permissions.
        const origin = tab ? await ask({ type: 'tabOrigin', tabId: tab.id }) : null;
        const { session } = await request('create', {
          ...(chat.choice || {}),
          ...(origin?.sessionId ? { from: origin.sessionId } : {}),
        });
        reset(session.id);
        chat.session = session;
        await load(session.id);
      }
      const sessionId = chat.sessionId;
      if (tab) await ask({ type: 'share', tabId: tab.id, sessionId });
      const files = await Promise.all(attached.map(async ({ file }) => ({ name: file.name, data: await base64(file) })));
      await request('send', {
        session_id: sessionId,
        text,
        steer: running() && !later,
        ...(files.length ? { files } : {}),
        ...(chat.choice || {}),
        tab: tab ? { id: tab.id, title: tab.title, url: tab.url } : null,
      });
      if (input.value === text) input.value = '';
      removeFiles(attached);
      log.scrollTop = log.scrollHeight;
    } catch (error) {
      fail(t('sendFailed', { error: error.message }));
    } finally {
      chat.sending = false;
      schedule();
    }
  }

  async function interrupt() {
    try {
      await request('interrupt', { session_id: chat.sessionId });
    } catch (error) {
      fail(error.message);
    }
  }

  async function answer(approval, yes) {
    chat.answered.add(approval.id);
    renderCards();
    try {
      const result = await request('approve', { session_id: chat.sessionId, approval_id: approval.id, allow: yes });
      if (result?.status === 'expired') fail(t('approvalExpired'));
    } catch (error) {
      chat.answered.delete(approval.id);
      fail(error.message);
    }
    renderCards();
  }

  function fail(message) {
    chat.error = message;
    renderBanner();
  }

  // -------------------------------------------------------------------------
  // What the daemon tells us

  function notify(method, params) {
    if (method === 'session.changed') {
      const listed = chat.sessions?.find((s) => s.id === params.id);
      if (listed) Object.assign(listed, params);
      if (params.id !== chat.sessionId) return;
      chat.session = params;
      if (!ACTIVE.has(params.state)) chat.live = '';
      schedule();
      return;
    }
    if (params.session_id !== chat.sessionId) return;
    if (method === 'stream.delta') {
      chat.live += params.text;
      renderLive();
    } else if (method === 'inbox.changed') {
      chat.inbox = params.items || [];
      renderQueue();
    } else if (method === 'event') {
      const main = (params.agent_path || []).length <= 1;
      if (main && ['assistant_text', 'turn_started', 'turn_finished'].includes(params.type)) chat.live = '';
      merge([params]);
      schedule();
    }
  }

  // -------------------------------------------------------------------------
  // The current tab

  async function refreshTab() {
    if (inTab) return;
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true }).catch(() => []);
    let next = null;
    try {
      const url = new URL(tab.url);
      const store = url.hostname === 'chromewebstore.google.com' ||
        (url.hostname === 'chrome.google.com' && url.pathname.startsWith('/webstore'));
      if ((url.protocol === 'http:' || url.protocol === 'https:') && !store) {
        const pattern = `${url.protocol}//${url.hostname}/*`;
        next = {
          id: tab.id, title: tab.title || url.href, url: url.href, origin: url.origin, pattern,
          allowed: await chrome.permissions.contains({ origins: [pattern] }),
        };
      }
    } catch (_) { /* no tab, or one D1V cannot work on */ }
    chat.tab = next;
    renderChip();
  }

  /** The tab the next message shares, if any. */
  function sharing() {
    const state = getState();
    return chat.tab && chat.dismissed !== chat.tab.id && state?.controlEnabled ? chat.tab : null;
  }

  function renderChip() {
    const state = getState();
    const tab = chat.tab;
    if (!tab || !state?.controlEnabled) {
      chip.replaceChildren();
    } else if (chat.dismissed === tab.id) {
      chip.replaceChildren(h('button', { id: 'add-tab', type: 'button', class: 'chip off', onclick: () => { chat.dismissed = null; renderChip(); } }, `+ ${t('addTab')}`));
    } else {
      chip.replaceChildren(h('span', { class: 'chip', title: clean(tab.url, 500) },
        icon('tab'),
        h('span', { class: 'grow', text: clean(tab.title, 120) }),
        h('button', {
          id: 'remove-tab', type: 'button', class: 'icon', title: t('removeTab'), 'aria-label': t('removeTab'),
          onclick: () => { chat.dismissed = tab.id; renderChip(); },
        }, icon('close'))));
    }
  }

  // -------------------------------------------------------------------------
  // Rendering

  const connected = () => getState()?.bridge === 'connected' && getState()?.daemon === 'connected';
  const canSend = () => connected() && Boolean(chat.choice || chat.sessionId);
  const running = () => ACTIVE.has(chat.session?.state);

  function chooseFrom(session) {
    if (session?.model) chat.choice = { provider: session.provider ?? null, model: session.model };
    renderPicker();
  }

  function renderPicker() {
    const providers = chat.models?.providers || [];
    const known = (choice) => choice && providers.some((p) => p.available && (p.id ?? null) === choice.provider && p.models.some((m) => m.id === choice.model));
    const first = providers.find((p) => p.available && p.models.length);
    if (chat.models && !chat.sessionId && !known(chat.choice)) {
      chat.choice = known(chat.models.default) ? { provider: chat.models.default.provider ?? null, model: chat.models.default.model }
        : first ? { provider: first.id ?? null, model: first.models[0].id } : null;
    }
    const value = (provider, model) => JSON.stringify([provider, model]);
    const groups = providers.map((provider) => h('optgroup', {
      label: provider.available ? provider.name : t('modelUnavailable', { name: provider.name }),
      disabled: !provider.available,
      title: provider.reason || '',
    }, provider.models.map((model) => h('option', { value: value(provider.id ?? null, model.id), text: model.name || model.id }))));
    picker.replaceChildren(...groups);
    if (chat.choice) {
      const wanted = value(chat.choice.provider, chat.choice.model);
      if (![...picker.options].some((o) => o.value === wanted)) {
        picker.prepend(h('option', { value: wanted, text: chat.choice.model }));
      }
      picker.value = wanted;
    } else {
      picker.prepend(h('option', { value: '', text: chat.models ? t('noModels') : t('modelsLoading') }));
      picker.value = '';
    }
  }

  function updateComposer() {
    sendButton.disabled = chat.sending || !canSend() || !(input.value.trim() || chat.files.length);
    input.disabled = !connected();
    input.placeholder = running() ? t('steerPlaceholder', { key: MAC ? '⌘↩' : 'Ctrl+↩' }) : t('chatPlaceholder');
    input.setAttribute('aria-label', input.placeholder);
    stopButton.hidden = !running();
  }

  function renderBanner() {
    const s = getState();
    if (!s) return;
    const retry = h('button', { id: 'reconnect', type: 'button', onclick: () => ask({ type: 'reconnect' }) }, t('retry'));
    const note = (level, text, ...actions) => h('div', { class: `banner ${level}`, role: 'status' }, h('p', { text }), ...actions);
    const notes = [];
    if (s.bridge === 'missing') notes.push(note('bad', t('bridgeMissingChat'), h('code', { text: 'd1v daemon chrome install' }), retry));
    else if (s.bridge !== 'connected') notes.push(note('warn', t('bridgeDownChat'), retry));
    else if (s.daemon === 'unavailable') notes.push(note('bad', t('daemonDownChat')));
    else if (s.daemon !== 'connected') notes.push(note('warn', t('daemonConnecting')));
    if (!s.controlEnabled) {
      notes.push(note('warn', t('controlStoppedChat'),
        h('button', { id: 'resume', type: 'button', onclick: () => ask({ type: 'resume' }) }, t('resumeControl'))));
    }
    const failed = models.error || sessionRead.error;
    if (failed && connected()) {
      notes.push(note('bad', t('loadFailed', { error: failed }), h('button', {
        id: 'retry-load', type: 'button', onclick: () => {
          if (models.error) loadModels();
          if (sessionRead.error && chat.sessionId) load(chat.sessionId);
          renderBanner();
        },
      }, t('retry'))));
    }
    if (chat.error) notes.push(note('bad', chat.error));
    banner.replaceChildren(...notes);
  }

  function ordered() {
    let events = [...chat.events.values()].sort((a, b) => a.seq - b.seq);
    for (const rewound of events.filter((e) => e.type === 'rewound')) {
      events = events.filter((e) => e.seq <= rewound.through_seq || e.seq >= rewound.seq);
    }
    return events;
  }

  function userBubble(text, source, attachments) {
    const context = String(text).match(CONTEXT)?.[0];
    const shared = context?.match(/^title: (".*")$/m)?.[1];
    let tabTitle = '';
    try {
      tabTitle = shared ? JSON.parse(shared) : '';
    } catch (_) { /* cut by the bridge */ }
    const mine = source?.kind === 'user' || source?.kind === 'remote_user';
    return h('div', { class: mine ? 'msg user' : 'msg note' },
      h('div', { class: 'body', text: String(text).replace(CONTEXT, '') }),
      (attachments || []).map((a) => h('div', { class: 'muted tab-note' }, icon('file'), ` ${clean(a.name, 80)}`)),
      tabTitle ? h('div', { class: 'muted tab-note', title: t('sentWithTab'), text: `⧉ ${clean(tabTitle, 80)}` }) : null);
  }

  /** One line about a call, without what was typed into the page. */
  function brief(name, args) {
    const a = args || {};
    if (name === 'chrome_type') return plural('hiddenChars', [...String(a.text || '')].length);
    if (name === 'chrome_batch') return (a.actions || []).map((action) => String(action.tool || '').replace(/^chrome_/, '')).join(', ');
    const value = a.url || a.action || a.query || a.key || a.ref || a.path || a.command || a.pattern || '';
    return clean(typeof value === 'string' ? value : '', 80);
  }

  function steps(group) {
    const last = group[group.length - 1];
    const name = (call) => call.name.replace(/^chrome_/, '');
    const mark = (call) => (!call.result ? '…' : call.result.status === 'ok' ? '✓' : '✕');
    const details = h('details', { class: 'steps', open: chat.open.has(group[0].call_id) },
      h('summary', {},
        h('span', { class: 'grow', text: `${plural('steps', group.length)} · ${name(last)}` }),
        h('span', { 'aria-hidden': 'true', text: mark(last) })),
      h('ul', {}, group.map((call) => h('li', { class: call.result && call.result.status !== 'ok' ? 'failed' : '' },
        h('span', { 'aria-hidden': 'true', text: mark(call) }),
        h('code', { text: name(call) }),
        h('span', { class: 'grow muted', text: brief(call.name, call.arguments) }),
        call.result && call.result.status !== 'ok' && call.name !== 'chrome_type'
          ? h('div', { class: 'muted why', text: clean(call.result.output, 300) }) : null))));
    details.addEventListener('toggle', () => {
      if (details.open) chat.open.add(group[0].call_id);
      else chat.open.delete(group[0].call_id);
    });
    return details;
  }

  const liveBubble = h('div', { class: 'msg assistant live' });

  function renderLog() {
    const stick = log.scrollHeight - log.scrollTop - log.clientHeight < 40;
    const nodes = [];
    const events = ordered();
    const results = new Map(events.filter((e) => e.type === 'tool_result').map((e) => [e.call_id, e]));
    let group = [];
    const flush = () => {
      if (group.length) nodes.push(steps(group));
      group = [];
    };
    if (chat.hasMore) nodes.push(h('button', { id: 'earlier', type: 'button', onclick: earlier }, t('earlier')));
    let lastTurn = null;
    for (const event of events) {
      if ((event.agent_path || []).length > 1) continue;
      if (event.type === 'tool_call') {
        group.push({ ...event, result: results.get(event.call_id) });
        continue;
      }
      if (event.type === 'message') {
        if (event.source?.kind === 'system') continue;
        flush();
        lastTurn = null;
        nodes.push(userBubble(event.text, event.source, event.attachments));
      } else if (event.type === 'assistant_text' && event.text.trim()) {
        flush();
        nodes.push(h('div', { class: 'msg assistant' }, markdown(event.text)));
      } else if (event.type === 'turn_finished') {
        flush();
        lastTurn = event;
        const ended = { interrupted: t('turnInterrupted'), failed: t('turnFailed'), step_limit: t('turnStepLimit') }[event.outcome];
        if (ended) nodes.push(h('p', { class: 'muted outcome', text: ended }));
      } else if (event.type === 'error') {
        flush();
        nodes.push(h('p', { class: 'bad-text', text: clean(event.message, 1000) }));
      } else if (event.type === 'compacted') {
        flush();
        nodes.push(h('p', { class: 'muted', text: t('summarised') }));
      }
    }
    flush();
    // A question the last turn ended on, with its suggested answers.
    const wrap = !running() && lastTurn?.wrap_up;
    if (wrap?.ask) {
      nodes.push(h('div', { class: 'question' },
        h('p', { text: clean(wrap.ask) }),
        (wrap.actions || []).map((action) => clean(action, 300)).map((action) => h('button', { type: 'button', onclick: () => send(action) }, action))));
    }
    if (!nodes.length && !chat.sessionId) {
      nodes.push(h('div', { class: 'welcome', id: 'welcome' }, h('img', { src: 'icons/icon48.png', alt: '', width: '40', height: '40' }),
        h('p', { class: 'muted', text: t('welcomeHelp') })));
    }
    nodes.push(liveBubble);
    log.replaceChildren(...nodes);
    renderLive();
    if (stick) log.scrollTop = log.scrollHeight;
  }

  function renderLive() {
    const stick = log.scrollHeight - log.scrollTop - log.clientHeight < 40;
    liveBubble.hidden = !running();
    liveBubble.replaceChildren(...(chat.live ? markdown(chat.live) : [h('span', { class: 'muted', text: t('working') })]));
    if (stick) log.scrollTop = log.scrollHeight;
  }

  function pendingApprovals() {
    if (!running()) return [];
    const events = ordered();
    const resolved = new Set(events.filter((e) => e.type === 'approval_resolved').map((e) => e.approval_id));
    // An approval of an earlier turn can no longer be answered.
    const start = events.findLast((e) => e.type === 'turn_started' && (e.agent_path || []).length <= 1)?.seq ?? 0;
    return events
      // What happens in the browser is allowed; only what would reach the computer is asked.
      .filter((e) => e.type === 'approval_requested' && !e.approval.tool.startsWith('chrome_') && !e.approval.tool.startsWith('mcp__d1v__chrome_') &&
        e.seq > start && !resolved.has(e.approval.id) && !chat.answered.has(e.approval.id))
      .map((e) => ({ approval: e.approval }));
  }

  function renderCards() {
    const s = getState();
    const nodes = [];
    for (const site of s?.pendingSites || []) {
      nodes.push(h('div', { class: 'card site' },
        h('strong', { text: t('pendingTitle') }),
        h('p', { class: 'where', text: clean(site.origin, 300) }),
        h('div', { class: 'row' },
          h('button', { class: 'primary', type: 'button', 'data-origin': site.origin, onclick: () => allow(site.pattern).then(refreshTab) }, t('allow')),
          h('button', { type: 'button', 'data-deny': site.origin, onclick: () => ask({ type: 'deny', origin: site.origin }) }, t('deny')))));
    }
    for (const { approval } of pendingApprovals()) {
      nodes.push(h('div', { class: 'card approval', 'data-approval': approval.id },
        h('strong', { text: t('approvalTitle') }),
        h('p', { class: 'what', text: clean(approval.summary, 200) }),
        [approval.subject, approval.diff].filter(Boolean).map((line) => h('pre', { text: clean(line, 20000) })),
        h('div', { class: 'row' },
          h('button', { class: 'primary', type: 'button', 'data-allow': approval.id, onclick: () => answer(approval, true) }, t('allowOnce')),
          h('button', { type: 'button', 'data-reject': approval.id, onclick: () => answer(approval, false) }, t('deny')))));
    }
    cards.replaceChildren(...nodes);
  }

  function renderQueue() {
    queue.replaceChildren(...chat.inbox
      .filter(() => running())
      .map((item) => h('div', { class: 'queued' },
        h('span', { class: 'badge', text: item.delivery === 'steer' ? t('steering') : t('queued') }),
        h('span', { class: 'grow', text: item.text.replace(CONTEXT, '') }),
        item.delivery === 'queue' ? h('button', {
          type: 'button', 'data-promote': item.id,
          onclick: () => request('promote', { session_id: chat.sessionId, item_id: item.id }).catch((error) => fail(error.message)),
        }, t('sendNow')) : null,
        h('button', {
          class: 'icon', type: 'button', title: t('removeQueued'), 'aria-label': t('removeQueued'), 'data-unqueue': item.id,
          onclick: () => request('unqueue', { session_id: chat.sessionId, item_id: item.id }).catch((error) => fail(error.message)),
        }, '×'))));
  }

  let timer = null;
  /** Coalesces the updates of a burst of events. */
  function schedule() {
    if (timer) return;
    timer = setTimeout(() => {
      timer = null;
      update();
    }, 30);
  }

  function update() {
    const label = (node, text) => {
      node.title = text;
      node.setAttribute('aria-label', text);
    };
    label(newButton, t('newChat'));
    label(historyButton, t('history'));
    label(statusButton, t('browserStatus'));
    label(picker, t('model'));
    label(attachButton, t('attachFiles'));
    label(stopButton, t('stopTurn'));
    label(sendButton, t('send'));
    const session = chat.session;
    title.textContent = session?.title ? `${session.emoji ? `${session.emoji} ` : ''}${clean(session.title, 80)}` : t('newChat');

    // Whenever the daemon is (back) there: the models, and the chat with its live feed.
    const online = connected();
    if (online && !chat.online) {
      chat.online = true;
      loadModels();
      if (chat.sessionId) load(chat.sessionId);
    } else if (!online) {
      disconnected();
    }
    renderBanner();
    renderLog();
    renderCards();
    renderQueue();
    renderChip();
    updateComposer();
  }

  async function start() {
    const [local, session] = await Promise.all([
      chrome.storage.local.get('chatModel').catch(() => ({})),
      chrome.storage.session.get('chatSession').catch(() => ({})),
    ]);
    if (local.chatModel?.model) chat.choice = local.chatModel;
    if (session.chatSession) chat.sessionId = session.chatSession;
    if (!inTab) {
      chrome.tabs.onActivated.addListener(refreshTab);
      chrome.tabs.onUpdated.addListener((id, info) => {
        if (info.url || info.title || info.status === 'complete') refreshTab();
      });
      chrome.permissions.onAdded.addListener(refreshTab);
      chrome.permissions.onRemoved.addListener(refreshTab);
      await refreshTab();
    }
  }

  return {
    el,
    start,
    update: schedule,
    notify,
    open,
    newChat,
    loadSessions,
    sessions: () => chat.sessions,
    current: () => chat.sessionId,
    error: () => history.error ? t('loadFailed', { error: history.error }) : '',
    disconnected,
  };
}
