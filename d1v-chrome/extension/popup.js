// Popup: connection state, the session using the browser, the per-site allow list
// and the "Stop agent control" switch. Site permissions are requested here because
// chrome.permissions.request needs a click from the user.

const $ = (id) => document.getElementById(id);

function ask(message) {
  return chrome.runtime.sendMessage(message);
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

function setRow(id, level, text) {
  const row = $(id);
  row.className = 'row ' + level;
  $(id + '-text').textContent = text;
}

function item(label, buttonText, onClick, primary) {
  const li = document.createElement('li');
  const span = document.createElement('span');
  span.textContent = label;
  const button = document.createElement('button');
  button.textContent = buttonText;
  if (primary) button.className = 'primary';
  button.addEventListener('click', onClick);
  li.append(span, button);
  return li;
}

async function allow(pattern) {
  // Must run directly in the click handler: Chrome shows its own permission prompt.
  const granted = await chrome.permissions.request({ origins: [pattern] }).catch(() => false);
  if (granted) await ask({ type: 'sitesChanged' });
  await render();
}

async function render() {
  const state = await ask({ type: 'state' }).catch(() => null);
  if (!state || state.error) {
    setRow('bridge', 'bad', 'The extension is starting…');
    return;
  }
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });

  if (state.bridge === 'connected') setRow('bridge', 'ok', 'Bridge connected');
  else if (state.bridge === 'missing') setRow('bridge', 'bad', 'Bridge not installed');
  else setRow('bridge', 'warn', 'Bridge disconnected');
  $('bridge-help').hidden = state.bridge !== 'missing';
  $('reconnect').hidden = state.bridge === 'connected';

  const daemonText = {
    connected: 'D1V daemon connected',
    connecting: 'Connecting to the D1V daemon…',
    unavailable: 'D1V daemon not running',
    unknown: 'D1V daemon: unknown',
  }[state.daemon] || state.daemon;
  setRow('daemon', state.daemon === 'connected' ? 'ok' : state.daemon === 'unavailable' ? 'bad' : 'warn', daemonText);
  $('daemon-help').hidden = state.daemon !== 'unavailable';
  $('daemon').title = state.daemonDetail || '';

  $('session').textContent = state.session
    ? `Used by session: ${state.session.title || state.session.id}${state.activeCalls ? ' (working…)' : ''}`
    : 'No session has used the browser yet.';

  // This tab.
  const pattern = tab && patternOf(tab.url || '');
  $('tab-url').textContent = tab ? tab.url || '' : '';
  const shared = tab && state.sharedTabIds.includes(tab.id);
  $('tab-shared').textContent = shared ? 'Shared with the agent (D1V group)' : 'Not shared';
  $('share').hidden = !tab || shared || !pattern;
  const allowed = pattern && (await chrome.permissions.contains({ origins: [pattern] }));
  $('tab-site').textContent = !pattern ? 'D1V does not work on this page' : allowed ? 'Site allowed' : 'Site not allowed';
  $('allow-current').hidden = !pattern || allowed;
  $('allow-current').onclick = () => allow(pattern);
  $('share').onclick = async () => {
    await ask({ type: 'share', tabId: tab.id });
    await render();
  };

  // Requests from the agent.
  const pending = $('pending');
  pending.replaceChildren(...state.pendingSites.map((site) => item(site.origin, 'Allow', () => allow(site.pattern), true)));
  $('pending-section').hidden = state.pendingSites.length === 0;

  // Allowed sites.
  const list = $('allowed');
  list.replaceChildren(...state.allowedSites.map((origin) => item(origin.replace(/\/\*$/, ''), 'Remove', async () => {
    await chrome.permissions.remove({ origins: [origin] }).catch(() => false);
    await render();
  })));
  $('allowed-empty').hidden = state.allowedSites.length > 0;

  // Control.
  $('stop').hidden = !state.controlEnabled;
  $('resume').hidden = state.controlEnabled;
  $('control-note').textContent = state.controlEnabled
    ? `The agent works only in the "D1V" tab group, on allowed sites. ${state.attached ? `Attached to ${state.attached} tab(s).` : ''}`
    : 'Agent control is stopped: every browser call is refused and the tools are hidden from the agent.';
}

$('stop').addEventListener('click', async () => {
  await ask({ type: 'stop' });
  await render();
});
$('resume').addEventListener('click', async () => {
  await ask({ type: 'resume' });
  await render();
});
$('reconnect').addEventListener('click', async () => {
  await ask({ type: 'reconnect' });
  setTimeout(render, 500);
});

render();
setInterval(render, 2000);
