// The side panel's chat view. It talks to the d1v daemon through the service worker
// and the bridge, which allow only a few methods and only for the panel's own chats.
//
// The view is built once and updated in parts, so typing, focus and scrolling survive
// the state updates and the streamed text.

import { h, clean } from './dom.js';
import { markdown } from './markdown.js';
import * as i18n from './i18n.js';

const { t, plural } = i18n;

// What the bridge appends to a message for the agent; not the user's words.
const CONTEXT = /\n\n<browser-context>\n(?:(?!<browser-context>)[\s\S])*<\/browser-context>$/;
const ACTIVE = new Set(['running', 'waiting']);

export function createChat({ ask, go, getState, allow, inTab }) {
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
    targets: new Map(), // approval id -> what it would act on
    open: new Set(), // tool groups the user unfolded
    online: false,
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
  const stopButton = h('button', { id: 'stop-turn', type: 'button', onclick: interrupt });
  const sendButton = h('button', { id: 'send', class: 'primary', type: 'submit' });
  const form = h('form', { id: 'composer' }, chip, input,
    h('div', { class: 'row' }, picker, stopButton, sendButton));
  const title = h('h1', { id: 'chat-title' });
  const newButton = h('button', { class: 'icon', id: 'new-chat', type: 'button', onclick: newChat }, '✎');
  const historyButton = h('button', { class: 'icon', id: 'open-history', type: 'button', onclick: () => go('#/history') }, '☰');
  const statusButton = h('button', { class: 'icon', id: 'open-status', type: 'button', onclick: () => go('#/status') }, '◉');
  const el = h('div', { id: 'chat' },
    h('header', {}, h('span', { class: 'logo', 'aria-hidden': 'true' }, 'D1V'), title, newButton, historyButton, statusButton),
    banner, log, cards, queue, form);

  form.addEventListener('submit', (event) => {
    event.preventDefault();
    send(input.value);
  });
  input.addEventListener('keydown', (event) => {
    // Not while an input method is composing: Enter picks a candidate then.
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing && event.keyCode !== 229) {
      event.preventDefault();
      send(input.value);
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
    try {
      chat.models = await request('models', {});
      renderPicker();
      updateComposer();
    } catch (error) {
      fail(t('loadFailed', { error: error.message }));
    }
  }

  function reset(sessionId) {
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
    try {
      const result = await request('open', { session_id: sessionId });
      if (chat.sessionId !== sessionId) return;
      chat.session = result.session;
      chat.hasMore = result.has_more;
      chat.inbox = result.inbox || [];
      chat.live = result.live_text || '';
      merge(result.events);
      chooseFrom(result.session);
    } catch (error) {
      if (chat.sessionId !== sessionId) return;
      // Archived or deleted since: start over.
      if (error.code === 'not_allowed' || /not found|no session/i.test(error.message)) reset(null);
      else fail(t('loadFailed', { error: error.message }));
    }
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
    try {
      chat.sessions = (await request('sessions', {})).sessions;
    } catch (error) {
      chat.sessions = [];
      fail(t('loadFailed', { error: error.message }));
    }
  }

  async function send(text) {
    if (chat.sending || !text.trim() || !canSend()) return;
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
        const { session } = await request('create', chat.choice || {});
        reset(session.id);
        chat.session = session;
        await load(session.id);
      }
      const sessionId = chat.sessionId;
      if (tab) await ask({ type: 'share', tabId: tab.id, sessionId });
      await request('send', {
        session_id: sessionId,
        text,
        ...(chat.choice || {}),
        tab: tab ? { id: tab.id, title: tab.title, url: tab.url } : null,
      });
      if (input.value === text) input.value = '';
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
        h('span', { class: 'grow', text: clean(tab.title, 120) }),
        h('button', {
          id: 'remove-tab', type: 'button', class: 'icon', title: t('removeTab'), 'aria-label': t('removeTab'),
          onclick: () => { chat.dismissed = tab.id; renderChip(); },
        }, '×')));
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
    sendButton.disabled = chat.sending || !canSend() || !input.value.trim();
    input.disabled = !connected();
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

  function userBubble(text, source) {
    const context = String(text).match(CONTEXT)?.[0];
    const shared = context?.match(/^title: (".*")$/m)?.[1];
    let tabTitle = '';
    try {
      tabTitle = shared ? JSON.parse(shared) : '';
    } catch (_) { /* cut by the bridge */ }
    const mine = source?.kind === 'user' || source?.kind === 'remote_user';
    return h('div', { class: mine ? 'msg user' : 'msg note' },
      h('div', { class: 'body', text: String(text).replace(CONTEXT, '') }),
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
        nodes.push(userBubble(event.text, event.source));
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
      nodes.push(h('div', { class: 'welcome', id: 'welcome' }, h('h2', { text: t('welcomeTitle') }), h('p', { class: 'muted', text: t('welcomeHelp') })));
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
      .filter((e) => e.type === 'approval_requested' && e.seq > start && !resolved.has(e.approval.id) && !chat.answered.has(e.approval.id))
      .map((e) => ({
        approval: e.approval,
        call: events.findLast((c) => c.type === 'tool_call' && c.call_id === e.approval.call_id),
      }));
  }

  function argumentsOf({ approval, call }) {
    if (call?.arguments && typeof call.arguments === 'object') return call.arguments;
    try {
      return JSON.parse(approval.subject);
    } catch (_) {
      return {};
    }
  }

  function actionName(tool) {
    return {
      chrome_click: t('actionClick'),
      chrome_type: t('actionType'),
      chrome_press_key: t('actionKey'),
      chrome_navigate: t('actionNavigate'),
      chrome_tab_open: t('actionOpen'),
      chrome_tab_close: t('actionClose'),
      chrome_tab_activate: t('actionActivate'),
      chrome_evaluate: t('actionScript'),
      chrome_batch: t('actionBatch'),
    }[tool];
  }

  function originOf(url) {
    try {
      const parsed = new URL(url);
      return parsed.origin === 'null' ? clean(url, 200) : parsed.origin;
    } catch (_) {
      return '';
    }
  }

  /** What exactly is asked, one line each. All of it is data, shown as text. */
  function detailsOf(tool, args, target) {
    const one = (a, name) => {
      const lines = [];
      if (a.url) lines.push(a.url);
      if (a.action) lines.push(a.action);
      if (a.ref) lines.push(target?.label && name !== 'chrome_batch' ? target.label : a.ref);
      if (a.x !== undefined) lines.push(`x ${a.x}, y ${a.y}`);
      if (a.text !== undefined) lines.push(`“${a.text}”${a.submit ? ' ⏎' : ''}`);
      if (a.key) lines.push(a.key);
      if (a.expression) lines.push(a.expression);
      return lines.join(' · ');
    };
    if (tool === 'chrome_batch') {
      return (args.actions || []).map((action, i) => `${i + 1}. ${actionName(action.tool) || action.tool} ${one(action.arguments || {}, tool)}`);
    }
    return [one(args, tool)];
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
    for (const pending of pendingApprovals()) {
      const { approval } = pending;
      const browser = approval.tool.startsWith('chrome_');
      const args = argumentsOf(pending);
      let target = chat.targets.get(approval.id);
      if (browser && target === undefined) {
        chat.targets.set(approval.id, null);
        ask({ type: 'approvalTarget', args }).then((reply) => {
          chat.targets.set(approval.id, reply?.target || null);
          renderCards();
        }).catch(() => {});
      }
      const goes = approval.tool === 'chrome_navigate' || approval.tool === 'chrome_tab_open';
      const site = browser ? originOf(goes && args.url ? args.url : target?.url) : '';
      const lines = browser ? detailsOf(approval.tool, args, target) : [approval.subject, approval.diff];
      nodes.push(h('div', { class: 'card approval', 'data-approval': approval.id },
        h('strong', { text: t('approvalTitle') }),
        h('p', { class: 'what', text: actionName(approval.tool) || clean(approval.summary, 200) }),
        browser ? h('p', { class: 'where' }, h('span', { class: 'muted', text: `${t('approvalSite')} ` }), h('span', { text: clean(site, 300) || t('approvalSiteUnknown') })) : null,
        lines.filter(Boolean).map((line) => h('pre', { text: clean(line, 20000) })),
        h('div', { class: 'row' },
          h('button', { class: 'primary', type: 'button', 'data-allow': approval.id, onclick: () => answer(approval, true) }, t('allowOnce')),
          h('button', { type: 'button', 'data-reject': approval.id, onclick: () => answer(approval, false) }, t('deny')))));
    }
    cards.replaceChildren(...nodes);
  }

  function renderQueue() {
    queue.replaceChildren(...chat.inbox
      .filter((item) => item.delivery === 'queue' && running())
      .map((item) => h('div', { class: 'queued' },
        h('span', { class: 'badge', text: t('queued') }),
        h('span', { class: 'grow', text: item.text.replace(CONTEXT, '') }),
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
    input.placeholder = t('chatPlaceholder');
    input.setAttribute('aria-label', t('chatPlaceholder'));
    stopButton.textContent = t('stopTurn');
    sendButton.textContent = t('send');
    const session = chat.session;
    title.textContent = session?.title ? `${session.emoji ? `${session.emoji} ` : ''}${clean(session.title, 80)}` : t('newChat');

    // Whenever the daemon is (back) there: the models, and the chat with its live feed.
    const online = connected();
    if (online && !chat.online) {
      chat.online = true;
      loadModels();
      if (chat.sessionId) load(chat.sessionId);
    } else if (!online) {
      chat.online = false;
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
    error: () => chat.error,
    disconnected: () => { chat.online = false; },
  };
}
