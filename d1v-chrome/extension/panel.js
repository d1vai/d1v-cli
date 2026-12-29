// The side panel (and, as options.html, the settings page in a tab).
//
// Views are picked by the URL hash: "#/" the chat (chat.js), "#/history" its earlier
// chats, "#/status" what the agent may do in this browser, "#/settings" and its
// sub-pages "#/settings/sites", "/behaviour", "/connection", "/about". The worker
// pushes its state over a port; when the worker is suspended the port closes and the
// panel reconnects (which wakes it) and asks for the state again. The last known
// state also lives in chrome.storage.session, so the panel renders at once.

import { createChat } from './chat.js';
import { h, clean } from './dom.js';
import * as i18n from './i18n.js';
import * as Settings from './settings.js';

const { t, plural } = i18n;
const OPTIONS_PAGE = location.pathname.endsWith('/options.html');
const app = document.getElementById('app');

let state = null;
let settings = Settings.DEFAULTS;
let port = null;
let reconnectTimer = null;

// ---------------------------------------------------------------------------
// Worker connection

function connect() {
  clearTimeout(reconnectTimer);
  try {
    port = chrome.runtime.connect({ name: 'panel' });
  } catch (_) {
    reconnectTimer = setTimeout(connect, 500);
    return;
  }
  port.onMessage.addListener((message) => {
    if (message.type === 'chat') {
      chat.notify(message.method, message.params);
    } else if (message.type === 'state') {
      applyState(message.state);
    }
  });
  port.onDisconnect.addListener(() => {
    // The worker went away (suspended or restarted): come back and re-sync.
    port = null;
    chat.disconnected();
    reconnectTimer = setTimeout(connect, 250);
  });
  port.postMessage({ type: 'sync' });
}

function applyState(next) {
  if (next.connectionId !== state?.connectionId || next.bridge !== 'connected' || next.daemon !== 'connected') {
    chat.disconnected();
  }
  state = next;
  render();
}

async function ask(message) {
  const reply = await chrome.runtime.sendMessage(message);
  if (reply?.state) applyState(reply.state);
  return reply;
}

const chat = createChat({
  ask: (message) => ask(message),
  go: (hash) => go(hash),
  getState: () => state,
  allow: (pattern) => allow(pattern),
  inTab: OPTIONS_PAGE,
});

// ---------------------------------------------------------------------------
// Small DOM helpers

function section(title, ...children) {
  return h('section', { 'aria-label': title }, h('h2', { text: title }), ...children);
}

function statusRow(level, text, id) {
  return h('div', { class: `status ${level}`, id }, h('span', { class: 'dot', 'aria-hidden': 'true' }), h('span', { text }));
}

function header(title, { back, settings: gear } = {}) {
  const left = back
    ? h('button', { class: 'icon', id: 'back', 'aria-label': t('back'), title: t('back'), onclick: () => go(back) }, '←')
    : h('span', { class: 'logo', 'aria-hidden': 'true' }, 'D1V');
  const right = (back && !gear) || OPTIONS_PAGE
    ? h('span')
    : h('button', { class: 'icon', id: 'open-settings', 'aria-label': t('settings'), title: t('settings'), onclick: () => go('#/settings') }, '⚙');
  return h('header', {}, left, h('h1', { text: title }), right);
}

function go(hash) {
  if (location.hash === hash) render();
  else location.hash = hash;
}

function patternOf(url) {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
    return `${parsed.protocol}//${parsed.hostname}/*`;
  } catch (_) {
    return null;
  }
}

async function allow(pattern) {
  // Runs straight from the click: Chrome shows its own permission prompt.
  const granted = await chrome.permissions.request({ origins: [pattern] }).catch(() => false);
  await ask({ type: granted ? 'sitesChanged' : 'state' });
}

// ---------------------------------------------------------------------------
// Views

function viewMain() {
  const s = state;
  const nodes = [header(t('browserStatus'), { back: '#/', settings: true })];

  // Connection.
  const bridge = s.bridge === 'connected'
    ? statusRow('ok', t('bridgeConnected'), 'bridge-status')
    : s.bridge === 'missing'
      ? statusRow('bad', t('bridgeMissing'), 'bridge-status')
      : statusRow('warn', t('bridgeDisconnected'), 'bridge-status');
  const daemonText = {
    connected: t('daemonConnected'),
    connecting: t('daemonConnecting'),
    unavailable: t('daemonUnavailable'),
  }[s.daemon] || t('daemonUnknown');
  const daemonLevel = s.daemon === 'connected' ? 'ok' : s.daemon === 'unavailable' ? 'bad' : 'warn';
  const daemon = statusRow(daemonLevel, daemonText, 'daemon-status');
  if (s.daemonDetail) daemon.title = s.daemonDetail;
  nodes.push(section(t('connection'),
    bridge,
    s.bridge === 'missing' ? h('p', { class: 'muted' }, t('bridgeMissingHelp'), ' ', h('code', { text: 'd1v daemon chrome install' })) : null,
    s.bridge !== 'connected' ? h('button', { id: 'reconnect', onclick: () => ask({ type: 'reconnect' }) }, t('retry')) : null,
    daemon,
    s.daemon === 'unavailable' ? h('p', { class: 'muted', text: t('daemonUnavailableHelp') }) : null,
  ));

  // Session.
  const session = s.session
    ? h('p', { id: 'session' },
      h('span', { class: 'emoji', 'aria-hidden': 'true' }, s.session.emoji || '🤖'), ' ',
      // The title comes from the agent: shown as is.
      h('strong', { text: s.session.title || s.session.id }),
      s.activeCalls ? h('span', { class: 'muted' }, ' · ', t('working')) : null)
    : h('p', { class: 'muted', id: 'session', text: t('noSession') });
  nodes.push(section(t('session'), session));

  // Pending site requests.
  if (s.pendingSites.length) {
    nodes.push(section(t('pendingTitle'),
      h('p', { class: 'muted', text: t('pendingHelp') }),
      h('ul', { id: 'pending', class: 'list' }, s.pendingSites.map((site) => h('li', {},
        h('span', { class: 'grow', text: site.origin }),
        h('button', { class: 'primary', 'data-origin': site.origin, onclick: () => allow(site.pattern) }, t('allow')),
        h('button', { 'data-deny': site.origin, onclick: () => ask({ type: 'deny', origin: site.origin }) }, t('deny')),
      )))));
  }

  // Shared tabs.
  nodes.push(section(t('sharedTabs'),
    s.sharedTabs.length
      ? h('ul', { id: 'tabs', class: 'list' }, s.sharedTabs.map((tab) => h('li', {},
        h('button', {
          class: 'link grow', title: tab.url,
          onclick: () => ask({ type: 'activate', tabId: tab.id }),
        }, tab.title || tab.url), // page title: as is
        workingBadge(tab.working),
        tab.active ? h('span', { class: 'badge', text: t('activeTab') }) : null,
        h('button', {
          class: 'icon', 'data-unshare': tab.id, title: t('stopSharing'), 'aria-label': t('stopSharing'),
          onclick: () => ask({ type: 'unshare', tabId: tab.id }),
        }, '×'))))
      : h('p', { class: 'muted', id: 'tabs', text: t('noSharedTabs') }),
    shareCurrentButton(),
  ));

  // Activity.
  nodes.push(section(t('activity'),
    s.activity.length
      ? h('ol', { id: 'activity', class: 'list activity', 'aria-live': 'polite' }, [...s.activity].reverse().map((entry) => h('li', { class: entry.ok ? '' : 'failed' },
        h('code', { text: entry.tool.replace(/^chrome_/, '') }),
        h('span', { class: 'grow muted', text: entry.origin || '' }),
        h('time', { datetime: new Date(entry.at).toISOString(), title: i18n.time(entry.at) }, i18n.ago(entry.at)),
        h('span', { class: 'muted', text: entry.ok ? `${i18n.number(Math.round(entry.ms))} ms` : t('failed') }),
      )))
      : h('p', { class: 'muted', id: 'activity', text: t('noActivity') }),
  ));

  // Control.
  nodes.push(section(t('control'),
    s.controlEnabled
      ? h('button', { class: 'danger', id: 'stop', onclick: () => ask({ type: 'stop' }) }, t('stopControl'))
      : h('button', { class: 'primary wide', id: 'resume', onclick: () => ask({ type: 'resume' }) }, t('resumeControl')),
    h('p', { class: 'muted', id: 'control-note' },
      s.controlEnabled
        ? `${t('controlNote')}${s.attached ? ' ' + plural('attachedCount', s.attached) : ''}`
        : t('controlStopped')),
  ));
  return nodes;
}

/** ⌛ while the agent works in a tab, ✋ while it waits for the user. */
function workingBadge(working) {
  if (!working) return null;
  const label = working === 'waiting' ? t('agentWaiting') : t('agentWorking');
  return h('span', { class: `badge ${working}`, title: label, 'aria-label': label }, working === 'waiting' ? '✋' : '⌛');
}

function shareCurrentButton() {
  const holder = h('div', { id: 'share-holder' });
  if (OPTIONS_PAGE) return holder;
  chrome.tabs.query({ active: true, currentWindow: true }).then(([tab]) => {
    if (!tab || !patternOf(tab.url || '') || state.sharedTabs.some((shared) => shared.id === tab.id)) return;
    holder.append(h('button', { id: 'share', onclick: () => ask({ type: 'share', tabId: tab.id }) }, t('shareThisTab')));
  }).catch(() => {});
  return holder;
}

function viewSettings() {
  const languages = h('select', {
    id: 'language',
    onchange: async (event) => {
      settings = await Settings.save({ language: event.target.value });
      await i18n.load(settings.language);
      render();
    },
  },
  h('option', { value: 'system', text: t('languageSystem') }),
  i18n.LANGUAGES.map((lang) => h('option', { value: lang, lang: lang.replace('_', '-'), text: i18n.nativeName(lang) })));
  languages.value = settings.language;
  const link = (hash, label, note) => h('li', {}, h('a', { href: hash, class: 'nav' }, h('span', { text: label }), h('span', { class: 'muted', text: note }), h('span', { 'aria-hidden': 'true' }, '›')));
  return [
    header(t('settings'), { back: OPTIONS_PAGE ? null : '#/status' }),
    section(t('language'),
      h('label', { class: 'field' }, h('span', { text: t('languageLabel') }), languages)),
    h('nav', { 'aria-label': t('settings') }, h('ul', { class: 'list nav-list' },
      link('#/settings/sites', t('sites'), t('sitesNote')),
      link('#/settings/behaviour', t('behaviour'), t('behaviourNote')),
      link('#/settings/connection', t('connection'), t('connectionNote')),
      link('#/settings/about', t('about'), t('aboutNote')),
    )),
  ];
}

function viewSites() {
  const s = state;
  return [
    header(t('sites'), { back: '#/settings' }),
    section(t('allowedSites'),
      h('p', { class: 'muted', text: t('sitesHelp') }),
      s.allowedSites.length
        ? h('ul', { id: 'allowed', class: 'list' }, s.allowedSites.map((origin) => h('li', {},
          h('span', { class: 'grow', text: origin.replace(/\/\*$/, '') }),
          h('button', {
            'data-revoke': origin,
            onclick: async () => {
              await chrome.permissions.remove({ origins: [origin] }).catch(() => false);
              await ask({ type: 'sitesChanged' });
            },
          }, t('revoke')))))
        : h('p', { class: 'muted', id: 'allowed', text: t('noAllowedSites') })),
    s.deniedSites.length
      ? section(t('deniedSites'), h('ul', { id: 'denied', class: 'list' }, s.deniedSites.map((origin) => h('li', {},
        h('span', { class: 'grow', text: origin }),
        h('button', { onclick: () => ask({ type: 'undeny', origin }) }, t('forget'))))))
      : null,
  ];
}

function viewBehaviour() {
  const update = async (patch) => {
    settings = await Settings.save(patch);
    render();
  };
  const format = h('select', { id: 'shot-format', onchange: (e) => update({ screenshotFormat: e.target.value }) },
    Settings.FORMATS.map((f) => h('option', { value: f, text: f.toUpperCase() })));
  format.value = settings.screenshotFormat;
  const quality = h('input', {
    id: 'shot-quality', type: 'range', min: '10', max: '100', step: '5', value: String(settings.screenshotQuality),
    disabled: settings.screenshotFormat === 'png',
    'aria-describedby': 'shot-quality-value',
    onchange: (e) => update({ screenshotQuality: Number(e.target.value) }),
  });
  const limit = h('input', {
    id: 'activity-limit', type: 'number', min: '10', max: '500', step: '10', value: String(settings.activityLimit),
    onchange: (e) => update({ activityLimit: Number(e.target.value) }),
  });
  const group = h('input', { id: 'auto-group', type: 'checkbox', checked: settings.autoGroup, onchange: (e) => update({ autoGroup: e.target.checked }) });
  return [
    header(t('behaviour'), { back: '#/settings' }),
    section(t('screenshots'),
      h('label', { class: 'field' }, h('span', { text: t('screenshotFormat') }), format),
      h('label', { class: 'field' }, h('span', { text: t('screenshotQuality') }), quality,
        h('output', { id: 'shot-quality-value', text: i18n.number(settings.screenshotQuality) })),
      h('p', { class: 'muted', text: t('screenshotHelp') })),
    section(t('tabs'),
      h('label', { class: 'check' }, group, h('span', { text: t('autoGroup') })),
      h('p', { class: 'muted', text: t('autoGroupHelp') })),
    section(t('activity'),
      h('label', { class: 'field' }, h('span', { text: t('activityLimit') }), limit)),
  ];
}

function viewConnection() {
  const s = state;
  const command = 'd1v daemon chrome install';
  const copy = h('button', {
    id: 'copy-install',
    onclick: async (event) => {
      await navigator.clipboard.writeText(command).catch(() => {});
      event.target.textContent = t('copied');
    },
  }, t('copy'));
  const browsers = (s.host?.browsers || []).filter((b) => b.detected || b.installed);
  return [
    header(t('connection'), { back: '#/settings' }),
    section(t('bridge'),
      statusRow(s.bridge === 'connected' ? 'ok' : s.bridge === 'missing' ? 'bad' : 'warn',
        s.bridge === 'connected' ? t('bridgeConnected') : s.bridge === 'missing' ? t('bridgeMissing') : t('bridgeDisconnected')),
      s.bridgeError ? h('p', { class: 'muted', text: s.bridgeError }) : null,
      h('p', { class: 'muted', text: t('installHelp') }),
      h('div', { class: 'copy' }, h('code', { text: command }), copy),
      browsers.length
        ? h('table', { id: 'browsers' },
          h('thead', {}, h('tr', {}, h('th', { text: t('browser') }), h('th', { text: t('state') }))),
          h('tbody', {}, browsers.map((b) => h('tr', {},
            h('td', { text: b.name }),
            h('td', { class: b.ok ? 'ok-text' : 'bad-text', text: b.ok ? t('registered') : b.installed ? t('brokenInstall') : t('notRegistered') })))))
        : h('p', { class: 'muted', text: t('browsersUnknown') })),
    section(t('daemon'),
      statusRow(s.daemon === 'connected' ? 'ok' : s.daemon === 'unavailable' ? 'bad' : 'warn',
        { connected: t('daemonConnected'), connecting: t('daemonConnecting'), unavailable: t('daemonUnavailable') }[s.daemon] || t('daemonUnknown')),
      s.daemonDetail ? h('p', { class: 'muted', text: s.daemonDetail }) : null,
      s.host?.socket ? h('p', {}, h('span', { class: 'muted', text: t('socket') + ' ' }), h('code', { text: s.host.socket })) : null),
    section(t('extension'),
      h('dl', {},
        h('dt', { text: t('extensionId') }), h('dd', {}, h('code', { id: 'extension-id', text: chrome.runtime.id })),
        h('dt', { text: t('version') }), h('dd', { text: chrome.runtime.getManifest().version }),
        s.host?.version ? [h('dt', { text: t('bridgeVersion') }), h('dd', { text: s.host.version })] : null)),
  ];
}

function viewAbout() {
  const points = ['aboutTabs', 'aboutSites', 'aboutNever', 'aboutApproval', 'aboutStop', 'aboutData', 'aboutLocal'];
  return [
    header(t('about'), { back: '#/settings' }),
    section(t('privacy'),
      h('p', { text: t('aboutIntro') }),
      h('ul', { class: 'bullets' }, points.map((key) => h('li', { text: t(key) }))),
      h('p', { class: 'muted', text: t('aboutNotCovered') })),
  ];
}

function viewHistory() {
  const sessions = chat.sessions();
  return [
    header(t('history'), { back: '#/' }),
    section(t('history'),
      chat.error() ? h('div', {},
        h('p', { class: 'bad-text', text: chat.error() }),
        h('button', { type: 'button', onclick: () => chat.loadSessions().then(render) }, t('retry'))) : null,
      h('button', { class: 'wide', id: 'history-new', onclick: () => { chat.newChat(); go('#/'); } }, t('newChat')),
      sessions === null && chat.error() ? null : sessions === null
        ? h('p', { class: 'muted', text: t('starting') })
        : sessions.length
          ? h('ul', { id: 'history', class: 'list' }, sessions.map((session) => h('li', {},
            h('button', {
              class: 'link grow', 'data-session': session.id,
              'aria-current': session.id === chat.current() ? 'true' : null,
              onclick: () => { chat.open(session.id); go('#/'); },
            }, `${session.emoji ? `${session.emoji} ` : ''}${clean(session.title || session.id, 120)}`),
            session.state === 'waiting' ? h('span', { class: 'badge waiting', title: t('agentWaiting') }, '✋') : null,
            session.state === 'running' ? h('span', { class: 'badge working', title: t('agentWorking') }, '⌛') : null,
            h('time', { class: 'muted', text: i18n.ago(session.updated_at) }))))
          : h('p', { class: 'muted', id: 'history', text: t('historyEmpty') })),
  ];
}

const VIEWS = {
  '#/history': viewHistory,
  '#/status': viewMain,
  '#/settings': viewSettings,
  '#/settings/sites': viewSites,
  '#/settings/behaviour': viewBehaviour,
  '#/settings/connection': viewConnection,
  '#/settings/about': viewAbout,
};

function render() {
  if (!state) {
    app.replaceChildren(header(t('appName')), h('p', { class: 'muted', id: 'starting', text: t('starting') }));
    return;
  }
  const hash = location.hash || (OPTIONS_PAGE ? '#/settings' : '#/');
  const view = VIEWS[hash];
  document.title = t('appName');
  app.dataset.view = hash;
  if (!view) {
    // The chat is built once and updates itself.
    if (chat.el.parentNode !== app) app.replaceChildren(chat.el);
    chat.update();
    return;
  }
  // Keep the focused control focused across re-renders.
  const focused = document.activeElement?.id;
  app.replaceChildren(...view().filter(Boolean));
  if (focused) document.getElementById(focused)?.focus();
}

window.addEventListener('hashchange', () => {
  if (location.hash === '#/history') chat.loadSessions().then(render);
  render();
  app.querySelector('h1')?.focus?.();
});

chrome.storage.onChanged.addListener(async (changes, area) => {
  if (area === 'local' && changes.settings) {
    const before = settings.language;
    settings = Settings.normalize(changes.settings.newValue);
    if (settings.language !== before) await i18n.load(settings.language);
    render();
  }
});

// Refreshes relative times ("1 minute ago").
setInterval(() => {
  if (state && location.hash === '#/status') render();
}, 15000);

async function start() {
  settings = await Settings.load();
  await i18n.load(settings.language);
  const cached = await chrome.storage.session.get('panelState').catch(() => ({}));
  // A cached connection cannot serve chat requests until the worker confirms it.
  if (cached.panelState) state = { ...cached.panelState, daemon: 'connecting' };
  await chat.start();
  render();
  connect();
  if (location.hash === '#/history') chat.loadSessions().then(render);
}

start();
