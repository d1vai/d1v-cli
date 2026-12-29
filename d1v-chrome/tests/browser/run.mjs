#!/usr/bin/env node
// End-to-end checks in a real Chrome for Testing:
//   scripted model -> d1vd -> `d1v daemon chrome-bridge` (native messaging) -> extension -> page
//
//   node d1v-chrome/tests/browser/run.mjs            # headless (default)
//   D1V_HARNESS_MODE=headed node .../run.mjs          # a real window, placed off-screen
//   node .../run.mjs --only panel                     # tests whose name contains "panel"
//
// Each test prints PASS/FAIL; the process exits non-zero on any failure.

import fs from 'node:fs';
import { execFileSync } from 'node:child_process';
import * as L from './lib.mjs';
import { toolReply, textReply } from './lib.mjs';
import { checkLocales, checkMatching } from './check-locales.mjs';

const only = process.argv.includes('--only') ? process.argv[process.argv.indexOf('--only') + 1] : null;
const results = [];
const tests = [];
const test = (name, fn) => tests.push({ name, fn });

function assert(condition, message, detail) {
  if (!condition) {
    const error = new Error(message);
    if (detail !== undefined) error.detail = typeof detail === 'string' ? detail : JSON.stringify(detail, null, 2);
    throw error;
  }
}

/** The tool output without the untrusted-data wrapper. */
function body(result) {
  const match = result.output.match(/<<<browser-data[^\n]*\n([\s\S]*)\n<<<end-browser-data>>>/);
  return match ? match[1] : result.output;
}

let env;
let agent;
let site;
let tabId;

async function call(tool, args = {}) {
  return agent.call(tool, args);
}

async function ok(tool, args = {}) {
  const result = await call(tool, args);
  assert(result.status === 'ok', `${tool} failed`, result.output);
  return result;
}

async function refused(tool, args, pattern) {
  const result = await call(tool, args);
  assert(result.status !== 'ok', `${tool} should have been refused`, result.output);
  if (pattern) assert(pattern.test(result.output), `${tool}: unexpected refusal text`, result.output);
  return result;
}

async function js(expression) {
  return body(await ok('chrome_evaluate', { expression }));
}

const worker = (expression) => L.inWorker(env.cdp, expression);

// ---------------------------------------------------------------------------

test('locales: keys, plural categories, placeholders, language matching', async () => {
  const { problems } = checkLocales();
  problems.push(...await checkMatching());
  assert(!problems.length, 'locale problems', problems.join('\n'));
});

test('tab_open puts the tab in an orange "⌛ <session title>" working group', async () => {
  await agent.newSession('full_access', 'Browser harness');
  const empty = await ok('chrome_tabs_list');
  assert(/No tab is shared/.test(body(empty)), 'empty list first', empty.output);
  const open = await ok('chrome_tab_open', { url: site.url('/small') });
  assert(/<<<browser-data origin="http:\/\/127\.0\.0\.1:\d+">>>/.test(open.output), 'wrapped with the page origin', open.output);
  tabId = Number(open.output.match(/\[tab (\d+)\]/)[1]);
  const group = await L.until('the working group', () => worker(`chrome.tabs.get(${tabId}).then((t) => t.groupId === -1 ? null : chrome.tabGroups.get(t.groupId)).then((g) => g && g.title ? ({ title: g.title, color: g.color }) : null)`));
  assert(group.title === '⌛ Browser harness' && group.color === 'orange', 'group', group);
});

test('tabs_list shows only shared tabs and counts the others', async () => {
  const list = body(await ok('chrome_tabs_list'));
  assert(list.includes(`[tab ${tabId}] Small fixture`), 'lists the shared tab', list);
  assert(/1 other tab\(s\) are not shared/.test(list), 'counts the initial about:blank tab', list);
});

test('read_page: outline with refs, password fields marked, untrusted wrapper', async () => {
  const result = await ok('chrome_read_page');
  const text = body(result);
  assert(/heading "Small fixture" \[ref=e\d+\] \(level 1\)/.test(text), 'heading', text);
  assert(/textbox "Password" \[ref=e\d+\] \(password field\)/.test(text), 'password field marked', text);
  assert(/textbox "PIN" \[ref=e\d+\] \(password field\)/.test(text), 'autocomplete=current-password marked', text);
  assert(/button "Press me" \[ref=e\d+\]/.test(text), 'button', text);
  assert(result.output.includes('untrusted content from the web'), 'untrusted note', result.output);
  const again = body(await ok('chrome_read_page'));
  assert(again.match(/button "Press me" \[ref=(e\d+)\]/)[1] === text.match(/button "Press me" \[ref=(e\d+)\]/)[1], 'refs are stable across reads');
  const interactive = body(await ok('chrome_read_page', { interactive_only: true }));
  assert(!/- text "/.test(interactive) && /button "Press me"/.test(interactive), 'interactive_only drops text', interactive);
});

test('get_text returns innerText', async () => {
  const text = body(await ok('chrome_get_text'));
  assert(text.includes('Bottom of the page') && text.includes('URL: http://127.0.0.1'), 'text', text);
});

test('find matches text, labels and placeholders', async () => {
  assert(/\[ref=e\d+\] button "Press me"/.test(body(await ok('chrome_find', { query: 'press me' }))), 'by text');
  const byPlaceholder = body(await ok('chrome_find', { query: 'Search here' }));
  assert(/textbox "Search \(Search here\)"/.test(byPlaceholder), 'by placeholder', byPlaceholder);
  assert(/No visible element/.test(body(await ok('chrome_find', { query: 'hidden text' }))), 'hidden elements are not found');
});

test('guide: shared tab, live highlight, trusted click, fresh text, Esc and cleanup', async () => {
  const ref = body(await ok('chrome_find', { query: 'Press me' })).match(/ref=(e\d+)/)[1];
  const args = { tab_id: tabId, ref, caption: 'Click <Press me>', timeout_ms: 30000 };
  await refused('chrome_guide', { ...args, tab_id: -1 }, /not shared/);
  await refused('chrome_guide', { ...args, ref: 'e99999' }, /fresh refs/);
  await refused('chrome_guide', { ...args, expect_text: 'Small fixture' }, /already visible/);
  await refused('chrome_batch', { actions: [{ tool: 'chrome_guide', arguments: args }] }, /not allowed/);
  const { cdp } = env;
  const page = (await cdp.targets()).find((t) => t.url === site.url('/small'));
  const session = await cdp.attach(page.targetId);
  const evaluate = (expression) => cdp.evaluate(session, expression);
  const overlay = () => worker(`chrome.scripting.executeScript({ target: { tabId: ${tabId} }, func: () => {
    const root = chrome.dom.openOrClosedShadowRoot(document.documentElement.lastElementChild);
    return root && { caption: root.textContent, top: root.firstChild.getBoundingClientRect().top };
  }}).then((r) => r[0].result)`);
  const click = async () => {
    const { x, y } = await evaluate('document.getElementById("go").getBoundingClientRect().toJSON()');
    for (const type of ['mousePressed', 'mouseReleased']) {
      await cdp.send('Input.dispatchMouseEvent', { type, x: x + 6, y: y + 6, button: 'left', clickCount: 1 }, session);
    }
  };
  const start = await evaluate('window.clicks');
  const pending = call('chrome_guide', { ...args, expect_text: 'clicked:' + (start + 2) });
  const shown = await L.until('guide', overlay, { timeout: 4000 });
  assert(shown.caption.includes(args.caption), 'literal caption', shown);
  assert(await evaluate('window.clicks') === start, 'no automatic click');
  await evaluate('scrollBy(0, 30)');
  await L.until('guide to follow scroll', async () => (await overlay())?.top === shown.top - 30);
  await evaluate('document.getElementById("go").click()');
  await L.sleep(100);
  assert(await overlay(), 'synthetic click ignored');
  await click();
  const result = await pending;
  assert(result.status === 'ok' && body(result).includes('status=verified'), 'verified', result);
  assert(!await overlay(), 'removed on success');
  // A drawn control has no ref. Its guide is tied to the screenshot pixels.
  await evaluate(`(() => { const c=document.createElement('canvas'); c.id='guideCanvas'; c.width=140; c.height=60;
    c.style.cssText='position:fixed;left:100px;top:100px;width:140px;height:60px';
    const g=c.getContext('2d');g.fillStyle='#1680ff';g.fillRect(0,0,140,60);
    c.onclick=()=>{document.getElementById('out').textContent='canvas done'};document.body.append(c); })()`);
  const rectArgs = {tab_id: tabId, rect:[100,100,140,60], caption:'Click canvas', expect_text:'canvas done', timeout_ms:30000};
  await refused('chrome_guide', rectArgs, /fresh chrome_screenshot/);
  await ok('chrome_screenshot', {tab_id:tabId});
  const visual = call('chrome_guide', rectArgs);
  await L.until('canvas guide', overlay);
  for (const type of ['mousePressed','mouseReleased']) await cdp.send('Input.dispatchMouseEvent', {type,x:130,y:130,button:'left',clickCount:1}, session);
  assert(body(await visual).includes('status=verified'), 'canvas clicked and verified');
  await evaluate(`document.getElementById('out').textContent='';`);
  await ok('chrome_screenshot', {tab_id:tabId});
  await evaluate(`(()=>{const g=document.getElementById('guideCanvas').getContext('2d');g.fillStyle='#000';g.fillRect(0,0,140,60)})()`);
  await refused('chrome_guide', rectArgs, /target changed/);
  await evaluate(`document.getElementById('guideCanvas').remove()`);
  const clicked = call('chrome_guide', args);
  await L.until('second guide', overlay);
  await click();
  assert(body(await clicked).includes('status=clicked'), 'no expected text');
  const cancelled = refused('chrome_guide', args, /status=cancelled/);
  await L.until('third guide', overlay);
  await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape' }, session);
  await cancelled;
  await refused('chrome_guide', { ...args, timeout_ms: 150 }, /status=timeout/);
  assert(!await overlay(), 'removed on timeout');
  await cdp.send('Target.detachFromTarget', { sessionId: session });
});

test('click by ref and by coordinates (trusted CDP input)', async () => {
  const ref = body(await ok('chrome_find', { query: 'Press me' })).match(/ref=(e\d+)/)[1];
  const before = Number(await js('window.clicks'));
  await ok('chrome_click', { ref });
  assert(Number(await js('window.clicks')) === before + 1, 'clicked once');
  const rect = JSON.parse(await js('JSON.stringify(document.getElementById("go").getBoundingClientRect())'));
  await ok('chrome_click', { x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 });
  assert(Number(await js('window.clicks')) === before + 2, 'clicked by coordinates');
  assert(await js('String(window.__trusted ?? "n/a")') !== 'false', 'trusted');
});

test('type into a field, submit; refuse password fields and non-editable focus', async () => {
  const q = body(await ok('chrome_find', { query: 'Search here' })).match(/ref=(e\d+)/)[1];
  await ok('chrome_type', { ref: q, text: 'hello world', submit: true });
  assert(await js('document.getElementById("q").value') === 'hello world', 'typed');
  assert(await js('document.getElementById("out").textContent') === 'submitted:hello world', 'Enter submitted the form');
  const outline = body(await ok('chrome_read_page'));
  const pw = outline.match(/textbox "Password" \[ref=(e\d+)\]/)[1];
  const pin = outline.match(/textbox "PIN" \[ref=(e\d+)\]/)[1];
  await refused('chrome_type', { ref: pw, text: 'secret' }, /never types into password fields/);
  await refused('chrome_type', { ref: pin, text: '1234' }, /never types into password fields/);
  assert(await js('document.getElementById("pw").value + document.getElementById("pw2").value') === '', 'nothing typed');
  // Focus moved to the password field by the page itself: typing without a ref is refused.
  await js('document.getElementById("pw").focus(), "ok"');
  await refused('chrome_type', { text: 'secret', clear: false }, /password/);
  await js('document.activeElement.blur(), "ok"');
  await refused('chrome_type', { text: 'nowhere', clear: false }, /does not take text/);
});

test('press_key: keys and chords reach the page', async () => {
  await js('document.getElementById("keys").textContent = "keys:", document.getElementById("notes").focus(), "ok"');
  await ok('chrome_press_key', { key: 'a' });
  await ok('chrome_press_key', { key: 'Escape' });
  await ok('chrome_press_key', { key: 'shift+b' });
  const keys = await js('document.getElementById("keys").textContent');
  assert(keys.includes('a') && keys.includes('Escape') && keys.includes('B'), 'keys seen', keys);
  assert(await js('document.getElementById("notes").value') === 'aB', 'text keys typed', await js('document.getElementById("notes").value'));
  await refused('chrome_press_key', { key: 'hyper+x' }, /Unknown modifier/);
});

test('scroll by distance, to the bottom, and to an element', async () => {
  await ok('chrome_scroll', { to: 'top' });
  assert(/window at 400 of/.test(body(await ok('chrome_scroll', { dy: 400 }))), 'by 400');
  const bottom = body(await ok('chrome_scroll', { to: 'bottom' }));
  const [, at, max] = bottom.match(/window at (\d+) of (\d+)/).map(Number);
  assert(at === max && max > 0, 'at the bottom', bottom);
  await ok('chrome_scroll', { to: 'top' });
  const ref = body(await ok('chrome_find', { query: 'Bottom of the page' })).match(/ref=(e\d+)/)[1];
  await ok('chrome_scroll', { ref });
  assert(Number(await js('Math.round(scrollY)')) > 1000, 'scrolled to the element');
});

test('wait_for: selector, text, page load, timeout', async () => {
  await ok('chrome_navigate', { action: 'reload' });
  const found = body(await ok('chrome_wait_for', { selector: '.late', timeout_ms: 5000 }));
  assert(/Found after \d+ ms/.test(found), 'selector', found);
  await ok('chrome_wait_for', { text: 'Arrived later', timeout_ms: 5000 });
  await ok('chrome_wait_for', {});
  const missing = await refused('chrome_wait_for', { text: 'never there', timeout_ms: 600 }, /Not found within 600 ms/);
  assert(missing.daemonMs >= 600 && missing.daemonMs < 5000, 'waited about the timeout', missing.daemonMs);
  await refused('chrome_wait_for', { selector: '###', timeout_ms: 500 }, /invalid selector/);
});

test('screenshot: CSS-pixel JPEG by default, PNG on request', async () => {
  const jpeg = body(await ok('chrome_screenshot'));
  assert(/1280x\d+ JPEG/.test(jpeg) && /One image pixel is one CSS pixel/.test(jpeg), 'jpeg at CSS size', jpeg);
  const timing = fs.readFileSync(env.bridgeLog, 'utf8').trim().split('\n').filter((l) => l.includes('d1v_chrome::timing')).at(-1);
  assert(/tool=chrome_screenshot/.test(timing) && Number(timing.match(/image_bytes=(\d+)/)[1]) > 1000, 'the image reached the bridge', timing);
  const png = body(await ok('chrome_screenshot', { format: 'png' }));
  assert(/1280x\d+ PNG/.test(png), 'png', png);
  const webp = body(await ok('chrome_screenshot', { format: 'webp', quality: 60 }));
  assert(/1280x\d+ WEBP/.test(webp), 'webp', webp);
});

test('console_messages: levels and uncaught errors since attach', async () => {
  await ok('chrome_navigate', { action: 'reload' });
  await ok('chrome_wait_for', { text: 'Arrived later', timeout_ms: 5000 });
  await js('setTimeout(() => { throw new Error("boom from page"); }, 0), "ok"');
  await L.sleep(100);
  const all = body(await ok('chrome_console_messages'));
  assert(all.includes('[log] fixture loaded 42') && all.includes('[warning] a warning'), 'logs', all);
  assert(all.includes('Uncaught Error: boom from page'), 'uncaught error', all);
  const errors = body(await ok('chrome_console_messages', { level: 'error', clear: true }));
  assert(!errors.includes('[log]') && errors.includes('[error] an error'), 'level filter', errors);
  const after = body(await ok('chrome_console_messages'));
  assert(!after.includes('[error] an error'), 'clear forgot them', after);
});

test('network_requests: status, failures, filters', async () => {
  await ok('chrome_navigate', { action: 'reload' });
  await ok('chrome_wait_for', { text: 'Arrived later', timeout_ms: 5000 });
  const all = body(await ok('chrome_network_requests'));
  assert(/GET 200 Fetch http:\/\/127\.0\.0\.1:\d+\/api\/data\?x=1/.test(all), 'fetch 200', all);
  assert(/GET 404 Fetch .*\/api\/missing/.test(all), 'fetch 404', all);
  const failed = body(await ok('chrome_network_requests', { failed_only: true }));
  assert(failed.includes('/api/missing') && !failed.includes('/api/data'), 'failed_only', failed);
  const filtered = body(await ok('chrome_network_requests', { url_contains: '/api/data' }));
  assert(filtered.includes('/api/data') && !filtered.includes('/small'), 'url_contains', filtered);
});

test('evaluate: values, promises, exceptions', async () => {
  assert(await js('({ a: 1, b: [2, 3] })') === '{\n  "a": 1,\n  "b": [\n    2,\n    3\n  ]\n}', 'object');
  assert(await js('Promise.resolve(41 + 1)') === '42', 'promise');
  await refused('chrome_evaluate', { expression: 'null.x' }, /Uncaught TypeError/);
});

test('navigate: url, back, forward, reload; refuses non-http and the Web Store', async () => {
  await ok('chrome_navigate', { url: site.url('/other') });
  const back = await call('chrome_navigate', { action: 'back' });
  assert(back.status === 'ok' && /Small fixture/.test(body(back)), 'back', back.output + '\nhistory: ' + await js('history.length'));
  assert(/Other fixture/.test(body(await ok('chrome_navigate', { action: 'forward' }))), 'forward');
  await ok('chrome_navigate', { action: 'reload' });
  await refused('chrome_navigate', { url: 'chrome://settings' }, /Only http and https/);
  await refused('chrome_navigate', { url: 'javascript:alert(1)' }, /Only http and https/);
  await refused('chrome_navigate', { url: 'file:///etc/passwd' }, /Only http and https/);
  await refused('chrome_tab_open', { url: 'https://chromewebstore.google.com/detail/x' }, /Web Store/);
  await ok('chrome_navigate', { url: site.url('/small') });
});

test('tabs that are not shared are refused', async () => {
  const { targetId } = await env.cdp.send('Target.createTarget', { url: site.url('/other?user') });
  const userTab = await L.until('the user tab', () => worker(`chrome.tabs.query({}).then((ts) => ts.find((t) => t.url.endsWith('/other?user')))`));
  assert(userTab.groupId === -1, 'not grouped');
  for (const [tool, args] of [
    ['chrome_read_page', {}], ['chrome_click', { x: 1, y: 1 }], ['chrome_screenshot', {}],
    ['chrome_evaluate', { expression: '1' }], ['chrome_tab_close', {}], ['chrome_tab_activate', {}],
  ]) {
    await refused(tool, { ...args, tab_id: userTab.id }, /is not shared with the agent/);
  }
  assert(!body(await ok('chrome_tabs_list')).includes('?user'), 'not listed');
  // The user shares it by putting it in a group titled "D1V": now it works.
  await worker(`(async () => { const id = await chrome.tabs.group({ tabIds: [${userTab.id}] }); await chrome.tabGroups.update(id, { title: 'D1V' }); })()`);
  assert(/Other fixture/.test(body(await ok('chrome_read_page', { tab_id: userTab.id }))), 'usable once shared');
  // A shared tab the user moves to a browser page is refused.
  await worker(`chrome.tabs.update(${userTab.id}, { url: 'chrome://version' })`);
  await L.until('chrome://version', () => worker(`chrome.tabs.get(${userTab.id}).then((t) => t.url.startsWith('chrome://'))`));
  for (const tool of ['chrome_read_page', 'chrome_screenshot', 'chrome_get_text', 'chrome_evaluate']) {
    await refused(tool, { tab_id: userTab.id, ...(tool === 'chrome_evaluate' ? { expression: '1' } : {}) }, /does not work on this page/);
  }
  await ok('chrome_tab_close', { tab_id: userTab.id });
  void targetId;
});

test('tab_activate and tab_close', async () => {
  const second = await ok('chrome_tab_open', { url: site.url('/other'), background: true });
  const secondId = Number(second.output.match(/\[tab (\d+)\]/)[1]);
  assert(!(await worker(`chrome.tabs.get(${secondId}).then((t) => t.active)`)), 'opened in the background');
  await ok('chrome_tab_activate', { tab_id: secondId });
  assert(await worker(`chrome.tabs.get(${secondId}).then((t) => t.active)`), 'activated');
  await ok('chrome_tab_close', { tab_id: secondId });
  assert(!body(await ok('chrome_tabs_list')).includes(`[tab ${secondId}]`), 'closed');
  await ok('chrome_tab_activate', { tab_id: tabId });
});

test('auto-group: a tab opened by a shared page joins the group', async () => {
  await js(`window.open(${JSON.stringify(site.url('/other?popup'))}), "ok"`);
  await L.until('the opened tab in the group', async () => body(await ok('chrome_tabs_list')).includes('?popup'));
  const id = Number(body(await ok('chrome_tabs_list')).match(/\[tab (\d+)\][^\n]*\?popup/)[1]);
  await ok('chrome_tab_close', { tab_id: id });
  await ok('chrome_tab_activate', { tab_id: tabId });
});

test('working group: ✋ while waiting for the user, dissolved when the turn ends, user groups and names kept', async () => {
  const groupOf = (id) => worker(`chrome.tabs.get(${id}).then((t) => t.groupId === -1 ? null : chrome.tabGroups.get(t.groupId).then((g) => ({ id: g.id, title: g.title, color: g.color })))`);
  await agent.newSession('ask', 'Waiting test');
  const allow = async () => 'allow_once';
  // A read in the new session brings the tab into this session's group.
  await ok('chrome_read_page', { tab_id: tabId });
  await L.until('⌛ group', async () => (await groupOf(tabId))?.title === '⌛ Waiting test');
  let seenWhileWaiting = null;
  agent.onApproval = async () => {
    seenWhileWaiting = await L.until('✋ title', async () => {
      const group = await groupOf(tabId);
      return group?.title?.startsWith('✋') ? group : null;
    });
    return 'allow_once';
  };
  try {
    const ref = body(await ok('chrome_find', { query: 'Press me' })).match(/ref=(e\d+)/)[1];
    const clicked = await call('chrome_click', { ref });
    assert(clicked.approval && clicked.status === 'ok', 'asked, then clicked', clicked.output);
  } finally {
    agent.onApproval = allow;
  }
  assert(seenWhileWaiting.title === '✋ Waiting test' && seenWhileWaiting.color === 'orange', '✋ while waiting', seenWhileWaiting);
  await L.until('⌛ again', async () => (await groupOf(tabId))?.title === '⌛ Waiting test');

  // A tab the user keeps in a group of their own is used where it is, never moved.
  const own = await ok('chrome_tab_open', { url: site.url('/other?own'), background: true });
  const ownId = Number(own.output.match(/\[tab (\d+)\]/)[1]);
  const mine = await worker(`(async () => { await chrome.tabs.ungroup(${ownId}); const id = await chrome.tabs.group({ tabIds: [${ownId}] }); await chrome.tabGroups.update(id, { title: 'Mine', color: 'blue' }); return id; })()`);
  await ok('chrome_read_page', { tab_id: ownId });
  const ownGroup = await groupOf(ownId);
  assert(ownGroup.id === mine && ownGroup.title === 'Mine' && ownGroup.color === 'blue', 'own group untouched', ownGroup);

  // The turn ends: the working group is dissolved, the user's group stays, the tabs stay shared.
  await agent.endTurn();
  await L.until('dissolved', async () => (await groupOf(tabId)) === null);
  const after = await groupOf(ownId);
  assert(after && after.title === 'Mine', 'own group kept', after);
  const listed = body(await ok('chrome_tabs_list'));
  assert(listed.includes(`[tab ${tabId}]`) && listed.includes(`[tab ${ownId}]`), 'still shared in the next turn', listed);
  await ok('chrome_tab_close', { tab_id: ownId });

  // The next turn groups it again.
  await ok('chrome_read_page', { tab_id: tabId });
  await L.until('regrouped', async () => (await groupOf(tabId))?.title === '⌛ Waiting test');
  agent.onApproval = null;
  await agent.newSession('full_access', 'Browser harness');
  await ok('chrome_read_page', { tab_id: tabId });
});

test('working group: tabs that joined go back to where they were', async () => {
  const where = () => worker(`chrome.tabs.query({ currentWindow: true }).then((ts) => ts.map((t) => ({ id: t.id, groupId: t.groupId })))`);
  // The user's own tab sits between the agent's two tabs.
  const second = await ok('chrome_tab_open', { url: site.url('/other?second'), background: true });
  const secondId = Number(second.output.match(/\[tab (\d+)\]/)[1]);
  await agent.endTurn();
  await L.until('ungrouped', async () => (await where()).every((t) => t.groupId === -1));
  const { targetId } = await env.cdp.send('Target.createTarget', { url: site.url('/other?between') });
  const between = await L.until('the user tab', () => worker(`chrome.tabs.query({}).then((ts) => ts.find((t) => t.url.endsWith('?between')))`));
  await worker(`chrome.tabs.move(${secondId}, { index: -1 })`);
  const before = (await where()).map((t) => t.id);
  // A new turn uses the first tab, then the last: the last joins the first's group.
  await ok('chrome_read_page', { tab_id: tabId });
  await ok('chrome_read_page', { tab_id: secondId });
  const grouped = await where();
  assert(grouped.find((t) => t.id === secondId).groupId === grouped.find((t) => t.id === tabId).groupId, 'same group', grouped);
  await agent.endTurn();
  await L.until('back in place', async () => JSON.stringify((await where()).map((t) => t.id)) === JSON.stringify(before));
  assert((await where()).every((t) => t.groupId === -1), 'no group left');
  await worker(`chrome.tabs.remove(${between.id})`);
  await ok('chrome_tab_close', { tab_id: secondId });
  void targetId;
});

test('working group: a name the user gave the group is kept', async () => {
  const groupOf = (id) => worker(`chrome.tabs.get(${id}).then((t) => t.groupId === -1 ? null : chrome.tabGroups.get(t.groupId).then((g) => ({ id: g.id, title: g.title })))`);
  await agent.newSession('ask', 'Rename test');
  await ok('chrome_read_page', { tab_id: tabId });
  const { id } = await L.until('⌛ group', async () => {
    const group = await groupOf(tabId);
    return group?.title === '⌛ Rename test' ? group : null;
  });
  await worker(`chrome.tabGroups.update(${id}, { title: 'kept by the user' })`);
  await L.sleep(200);
  // Waiting would retitle the group to ✋; the user's name wins.
  let whileWaiting = null;
  agent.onApproval = async () => {
    await L.sleep(300);
    whileWaiting = await groupOf(tabId);
    return 'allow_once';
  };
  try {
    const ref = body(await ok('chrome_find', { query: 'Press me' })).match(/ref=(e\d+)/)[1];
    await ok('chrome_click', { ref });
  } finally {
    agent.onApproval = null;
  }
  assert(whileWaiting && whileWaiting.title === 'kept by the user', 'name kept while waiting', whileWaiting);
  assert((await groupOf(tabId)).title === 'kept by the user', 'name kept after');
  await agent.newSession('full_access', 'Browser harness');
  await L.until('dissolved', async () => (await groupOf(tabId)) === null);
  await ok('chrome_read_page', { tab_id: tabId });
  const group = await L.until('a new group', () => groupOf(tabId));
  assert(group.title === '⌛ Browser harness', 'the next session gets its own group', group);
});

test('sites: an unallowed site is refused, listed in the panel, Deny is remembered', async () => {
  const open = await ok('chrome_tab_open', { url: site.other('/small') });
  const otherId = Number(open.output.match(/\[tab (\d+)\]/)[1]);
  await refused('chrome_read_page', {}, /has not allowed D1V on http:\/\/localhost:\d+.*click "Allow"/s);
  await refused('chrome_screenshot', {}, /has not allowed/);
  await refused('chrome_click', { x: 1, y: 1 }, /has not allowed/);
  const panel = await L.openPanelTab(env.cdp);
  try {
    await L.until('the pending site with an Allow button', () => panel.eval(`!!document.querySelector('#pending [data-origin^="http://localhost"]')`));
    const badge = await worker(`chrome.action.getBadgeText({})`);
    assert(badge === '!', 'badge asks for attention', badge);
    await panel.click('#pending [data-deny^="http://localhost"]');
    await L.until('pending cleared', async () => !(await panel.eval(`!!document.getElementById('pending')`)));
    await refused('chrome_read_page', {}, /declined to let D1V work on http:\/\/localhost/);
    await panel.go('#/settings/sites');
    await panel.waitText(/localhost/, 'denied list');
    assert(/127\.0\.0\.1/.test(await panel.text()), 'allowed list shows 127.0.0.1');
    await panel.click('#denied button');
    await L.until('forgotten', async () => !(await panel.eval(`!!document.getElementById('denied')`)));
    await refused('chrome_read_page', {}, /has not allowed/);
    // "Allow" calls chrome.permissions.request from the click; Chrome then shows its own
    // prompt, which no automation can answer: check that the request is in flight.
    await panel.go('#/status');
    await L.until('pending again', () => panel.eval(`!!document.querySelector('#pending [data-origin^="http://localhost"]')`));
    await panel.eval(`window.__allowed = null; chrome.permissions.request = ((original) => (p) => { window.__asked = p; return original.call(chrome.permissions, p).then((v) => (window.__allowed = v)); })(chrome.permissions.request); true`);
    await panel.click('#pending [data-origin^="http://localhost"]');
    await L.until('the permission request', () => panel.eval('window.__asked && window.__asked.origins[0]'));
    assert(await panel.eval('window.__asked.origins[0]') === 'http://localhost/*', 'asks for the site pattern');
    await L.sleep(500);
    assert(await panel.eval('window.__allowed === null'), 'waiting for the user in Chrome\'s prompt');
  } finally {
    await panel.close();
    await call('chrome_tab_close', { tab_id: otherId });
    await call('chrome_tab_activate', { tab_id: tabId });
  }
});

test('panel: connection, session, tabs, activity; settings sub-pages; language switch', async () => {
  const panel = await L.openPanelTab(env.cdp);
  try {
    await panel.waitText(/Bridge connected/);
    const text = await panel.text();
    assert(/D1V daemon connected/.test(text), 'daemon state', text);
    assert(/Browser harness/.test(text), 'session title from the daemon', text);
    assert(/Small fixture/.test(text), 'shared tab', text);
    assert(await panel.eval(`document.querySelectorAll('#activity li').length`) > 5, 'activity');
    // New calls show up live.
    const before = await panel.eval(`document.querySelector('#activity li code').textContent`);
    await ok('chrome_get_text');
    await L.until('live activity', async () => (await panel.eval(`document.querySelector('#activity li code').textContent`)) === 'get_text');
    void before;
    // Settings and sub-pages, keyboard reachable.
    await panel.click('#open-settings');
    await panel.waitText(/Behaviour/);
    assert(await panel.eval(`[...document.querySelectorAll('a.nav')].every((a) => a.tabIndex === 0)`), 'links are focusable');
    for (const [hash, pattern] of [
      ['#/settings/connection', /pmgjgahooincifekbjadabibajipjdnc/],
      ['#/settings/about', /password fields/],
      ['#/settings/behaviour', /Quality/],
    ]) {
      await panel.go(hash);
      await panel.waitText(pattern, hash);
    }
    await panel.go('#/settings/connection');
    await panel.waitText(/d1vd\.sock/, 'socket path');
    // Behaviour: PNG screenshots.
    await panel.go('#/settings/behaviour');
    await panel.waitText(/Quality/);
    await panel.eval(`(() => { const s = document.getElementById('shot-format'); s.value = 'png'; s.dispatchEvent(new Event('change')); return true; })()`);
    await L.until('setting saved', () => worker(`chrome.storage.local.get('settings').then((s) => s.settings?.screenshotFormat === 'png')`));
    assert(/PNG/.test(body(await ok('chrome_screenshot'))), 'png from the setting');
    await panel.eval(`(() => { const s = document.getElementById('shot-format'); s.value = 'jpeg'; s.dispatchEvent(new Event('change')); return true; })()`);
    // Language: switch to Simplified Chinese without reloading.
    await panel.go('#/settings');
    await panel.waitText(/Display language/);
    await panel.eval(`(() => { const s = document.getElementById('language'); s.value = 'zh_CN'; s.dispatchEvent(new Event('change')); return true; })()`);
    await L.until('Chinese UI', async () => (await panel.eval('document.documentElement.lang')) === 'zh-CN');
    const zh = await panel.text();
    assert(/设置/.test(zh) && !/Display language/.test(zh), 'translated', zh);
    await panel.go('#/status');
    await L.until('main view in Chinese', async () => /网桥|桥接/.test(await panel.text()));
    assert(/Small fixture/.test(await panel.text()), 'page titles stay as they are');
    // Remembered: a new page opens in Chinese; the options page too.
    const second = await L.openPanelTab(env.cdp, 'options.html');
    try {
      await L.until('options page in Chinese', async () => (await second.eval('document.documentElement.lang')) === 'zh-CN');
      assert(await second.eval('location.pathname') === '/options.html' && /设置/.test(await second.text()), 'options page shows settings');
    } finally {
      await second.close();
    }
    // Russian plural forms through Intl.PluralRules.
    await panel.go('#/settings');
    await panel.eval(`(() => { const s = document.getElementById('language'); s.value = 'ru'; s.dispatchEvent(new Event('change')); return true; })()`);
    await L.until('Russian UI', async () => (await panel.eval('document.documentElement.lang')) === 'ru');
    // Back to the system default (English in this profile).
    await panel.eval(`(() => { const s = document.getElementById('language'); s.value = 'system'; s.dispatchEvent(new Event('change')); return true; })()`);
    await L.until('English again', async () => (await panel.eval('document.documentElement.lang')) === 'en');
  } finally {
    await panel.close();
  }
});

test('real side panel: toolbar click opens it; it renders', async () => {
  const behavior = await worker('chrome.sidePanel.getPanelBehavior()');
  assert(behavior.openPanelOnActionClick === true, 'openPanelOnActionClick', behavior);
  const manifest = await worker('chrome.runtime.getManifest()');
  assert(!manifest.action.default_popup && manifest.side_panel.default_path === 'panel.html', 'manifest');
  // sidePanel.open needs a user gesture, as the toolbar click gives. A click in an
  // extension page (CDP evaluation with userGesture) is one; the worker cannot get one.
  const page = await L.openPanelTab(env.cdp);
  const windowId = await page.eval('chrome.windows.getCurrent().then((w) => w.id)');
  const opened = await page.eval(`chrome.sidePanel.open({ windowId: ${windowId} }).then(() => 'ok', (e) => e.message)`, { userGesture: true });
  await page.close();
  if (opened !== 'ok') {
    results.push({ name: '  (side panel could not be opened here)', status: 'NOTE', detail: opened });
    return;
  }
  const target = await L.until('the side panel target', async () =>
    (await env.cdp.targets()).find((t) => t.url.startsWith(`chrome-extension://${L.EXTENSION_ID}/panel.html`)));
  const session = await env.cdp.attach(target.targetId);
  await L.until('the side panel to render', () => env.cdp.evaluate(session, `!!document.getElementById('prompt') && !document.getElementById('prompt').disabled`));
  await env.cdp.send('Target.closeTarget', { targetId: target.targetId }).catch(() => {});
  await env.cdp.send('Target.detachFromTarget', { sessionId: session }).catch(() => {});
});

test('select: exact option, events, disabled and ambiguous controls', async () => {
  await ok('chrome_navigate', { url: site.url('/small') });
  await js(`document.body.insertAdjacentHTML('beforeend', \`<label for="seat">Seat</label><select id="seat"><option value="">Choose</option><option value="aisle">Aisle</option><option value="window">Window</option><option value="hidden" hidden>Hidden</option><option value="disabled" disabled>Unavailable</option><option value="duplicate1">Duplicate</option><option value="duplicate2">Duplicate</option></select><label for="blocked">Blocked</label><select id="blocked" disabled><option>One</option></select><label for="multi">Multi</label><select id="multi" multiple><option>One</option></select>\`); window.optionEvents=[]; document.querySelector('#seat').addEventListener('input',e=>optionEvents.push([e.type,e.isTrusted])); document.querySelector('#seat').addEventListener('change',e=>optionEvents.push([e.type,e.isTrusted])); true`);
  const outline = body(await ok('chrome_read_page'));
  assert(outline.includes('options "Choose", "Aisle", "Window"'), 'visible options listed', outline);
  assert(!outline.includes('"Hidden"'), 'hidden option not listed', outline);
  const seat = outline.match(/combobox "Seat" \[ref=(e\d+)\]/)[1];
  const blocked = outline.match(/combobox "Blocked" \[ref=(e\d+)\]/)[1];
  const multi = outline.match(/listbox "Multi" \[ref=(e\d+)\]/)[1];
  await refused('chrome_type', { ref: seat, text: 'Duplicate' }, /Ambiguous option/);
  await refused('chrome_type', { ref: seat, text: 'Unavailable' }, /hidden or disabled/);
  await refused('chrome_type', { ref: seat, text: 'Hidden' }, /hidden or disabled/);
  await refused('chrome_type', { ref: seat, text: 'Missing' }, /No option matches/);
  await refused('chrome_type', { ref: blocked, text: 'One' }, /hidden or disabled/);
  await refused('chrome_type', { ref: multi, text: 'One' }, /Multiple-select/);
  const named = await ok('chrome_batch', { tab_id: tabId, actions: [['Seat', 'Window']] });
  assert(/Selected "Window" \(value "window"\)/.test(named.output), 'selected actual value', named.output);
  const state = JSON.parse(await js(`JSON.stringify({value:document.querySelector('#seat').value,events:optionEvents})`));
  assert(state.value === 'window' && JSON.stringify(state.events) === JSON.stringify([['input',false],['change',false]]), 'events and readback', state);
  await ok('chrome_type', { ref: seat, text: 'aisle' });
  assert(await js(`document.querySelector('#seat').value`) === 'aisle', 'exact value selection');
  await js(`document.querySelector('#seat').remove(); true`);
  await refused('chrome_type', { ref: seat, text: 'Window' }, /no longer on the page/);
});

test('batch: unique exact names, dynamic controls and mixed refs', async () => {
  await ok('chrome_navigate', { url: site.url('/small') });
  const ref = body(await ok('chrome_find', { query: 'Press me' })).match(/ref=(e\d+)/)[1];
  const batch = (actions) => ({ tab_id: tabId, actions });
  await refused('chrome_batch', batch(['Press']), /No visible control/);
  await refused('chrome_batch', batch(['Search']), /text fields/);
  await refused('chrome_batch', batch([['Press me', 'oops']]), /text fields/);
  await refused('chrome_batch', batch([['Password', 'secret']]), /password/i);
  await js(`document.getElementById("later").insertAdjacentHTML("afterend",
    '<button id="copy">Press me</button><button id="save" disabled>Save draft</button>'); true`);
  await refused('chrome_batch', batch(['Press me', 'Go']), /Ambiguous control name[\s\S]*1 action\(s\) not run/);
  await refused('chrome_batch', batch(['Save draft']), /disabled/);
  assert(Number(await js('window.clicks')) === 0, 'no accidental clicks');
  await js(`document.getElementById("copy").hidden = true;
    document.getElementById("go").addEventListener("click", () => document.getElementById("save").disabled = false);
    document.getElementById("save").onclick = () => document.body.dataset.saved = document.getElementById("q").value;
    true`);
  await ok('chrome_batch', { ...batch([['Search', 32], ['Press me'], 'Save draft', { tool: 'chrome_click', arguments: { ref } }]), checks: ['Search is 32; the enabled draft is ready.'] });
  assert(await js('document.body.dataset.saved') === '32', 'filled by exact name');
  assert(Number(await js('window.clicks')) === 2, 'named and ref clicks');
});

test('batch: several actions in one call; stops at the first failure', async () => {
  await ok('chrome_navigate', { url: site.url('/small') });
  const q = body(await ok('chrome_find', { query: 'Search here' })).match(/ref=(e\d+)/)[1];
  const result = await ok('chrome_batch', { actions: [
    { tool: 'chrome_type', arguments: { ref: q, text: 'batched' } },
    { tool: 'chrome_press_key', arguments: { key: 'Enter' } },
    { tool: 'chrome_wait_for', arguments: { text: 'submitted:batched', timeout_ms: 3000 } },
    { tool: 'chrome_get_text', arguments: {} },
  ] });
  const text = body(result);
  assert(/1\. chrome_type: ok/.test(text) && /4\. chrome_get_text: ok[\s\S]*submitted:batched/.test(text), 'all ran', text);
  assert((result.output.match(/<<<end-browser-data>>>/g) || []).length === 1, 'one wrapper');
  const stopped = await refused('chrome_batch', { actions: [
    { tool: 'chrome_click', arguments: { ref: 'e999999' } },
    { tool: 'chrome_get_text', arguments: {} },
  ] }, /1\. chrome_click: FAILED[\s\S]*1 action\(s\) not run/);
  void stopped;
  await refused('chrome_batch', { actions: [{ tool: 'chrome_tab_close', arguments: { tab_id: tabId } }] }, /not allowed in a batch/);
  assert(body(await ok('chrome_tabs_list')).includes(`[tab ${tabId}]`), 'the tab is still open');
});

test('stop agent control from the panel; resume', async () => {
  const panel = await L.openPanelTab(env.cdp);
  try {
    await ok('chrome_click', { x: 2, y: 2 });
    const attachedBefore = await worker(`chrome.debugger.getTargets().then((ts) => ts.filter((t) => t.attached && t.tabId === ${tabId}).length)`);
    assert(attachedBefore >= 1, 'debugger attached before', attachedBefore);
    await panel.click('#stop');
    await L.until('stopped', () => panel.eval(`!!document.getElementById('resume')`));
    await L.until('debugger detached', async () => (await worker(`chrome.debugger.getTargets().then((ts) => ts.filter((t) => t.attached && t.tabId === ${tabId}).length)`)) === 0)
      .catch(async (error) => { throw Object.assign(error, { detail: JSON.stringify(await worker(`chrome.debugger.getTargets()`)) }); });
    await L.until('re-registered without tools', () => L.logCount(env.bridgeLog, 'registered the chrome provider enabled=false') > 0);
    const refusedCall = await call('chrome_tabs_list');
    assert(refusedCall.status !== 'ok', 'call refused', refusedCall.output);
    const offered = (refusedCall.lastModelRequest.tools || []).filter((t) => t.function.name.startsWith('chrome_')).length;
    assert(offered === 0, 'tools hidden from the model', offered);
    assert(await worker(`chrome.action.getBadgeText({})`) === 'OFF', 'badge');
    await panel.click('#resume');
    await L.until('resumed', () => panel.eval(`!!document.getElementById('stop')`));
    const back = await call('chrome_tabs_list');
    const offeredAgain = (back.lastModelRequest.tools || []).filter((t) => t.function.name.startsWith('chrome_')).length;
    assert(offeredAgain === 18, 'tools back', offeredAgain);
    await ok('chrome_tabs_list');
  } finally {
    if (await panel.eval(`!!document.getElementById('resume')`).catch(() => false)) await panel.click('#resume');
    await panel.close();
  }
});

test('approvals: preset ask asks first; deny does not act; read_only refuses', async () => {
  await agent.newSession('ask', 'Approval test');
  const decisions = [];
  agent.onApproval = async (event) => {
    decisions.push(event.approval.tool);
    return decisions.length === 1 ? 'allow_once' : { decision: 'reject', feedback: 'leave the button alone' };
  };
  try {
    // chrome_evaluate would ask too: read the page's counter from the worker instead.
    const clicks = () => worker(`chrome.scripting.executeScript({ target: { tabId: ${tabId} }, world: 'MAIN', func: () => window.clicks }).then((r) => r[0].result)`);
    const base = await clicks();
    const ref = body(await ok('chrome_find', { query: 'Press me' })).match(/ref=(e\d+)/)[1];
    const allowed = await call('chrome_click', { ref });
    assert(allowed.approval && allowed.status === 'ok', 'asked, then clicked', allowed.output);
    const after = await clicks();
    assert(after === base + 1, 'the click happened', { base, after, output: allowed.output });
    const denied = await call('chrome_click', { ref });
    assert(denied.approval && denied.status !== 'ok', 'denied', denied.output);
    assert(/leave the button alone/.test(denied.output), 'the note reaches the model', denied.output);
    assert(await clicks() === base + 1, 'no click after deny');
    const read = await call('chrome_read_page');
    assert(!read.approval && read.status === 'ok', 'read-only tools do not ask');
  } finally {
    agent.onApproval = null;
  }
  await agent.newSession('read_only', 'Read-only test');
  const readOnly = await call('chrome_click', { x: 1, y: 1 });
  assert(readOnly.status !== 'ok', 'acting tool refused in read_only', readOnly.output);
  const names = (readOnly.lastModelRequest.tools || []).map((t) => t.function.name);
  assert(names.includes('chrome_read_page'), 'read-only tools still offered', names);
  await agent.newSession('full_access', 'Browser harness');
});

test('service worker suspension: a new bridge registers; calls and the panel recover', async () => {
  const panel = await L.openPanelTab(env.cdp);
  try {
    const activityBefore = await panel.eval(`document.querySelectorAll('#activity li').length`);
    const ms = await L.stopWorker(env);
    results.push({ name: `  (worker stop -> new bridge registered in ${Math.round(ms)} ms)`, status: 'NOTE' });
    const result = await ok('chrome_read_page');
    assert(/Small fixture/.test(body(result)), 'works after the restart');
    await ok('chrome_click', { x: 2, y: 2 });
    // The panel's port closed with the old worker; it reconnects and shows the new call.
    await L.until('panel re-synced', async () =>
      (await panel.eval(`document.querySelectorAll('#activity li').length`)) >= Math.min(activityBefore + 1, 50) &&
      (await panel.eval(`document.querySelector('#activity li code').textContent`)) === 'click');
    assert(/Bridge connected/.test(await panel.text()), 'panel shows the bridge connected');
  } finally {
    await panel.close();
  }
});

test('Chrome exits during a long wait_for; the daemon survives; relaunch reconnects', async () => {
  const pending = call('chrome_wait_for', { text: 'never there', timeout_ms: 30000 });
  await L.sleep(1500);
  await env.quitChrome();
  const result = await pending;
  assert(result.status !== 'ok' && /Chrome closed the D1V bridge/.test(result.output), 'the call says Chrome went away', result.output);
  const hello = await env.client.call('hello', { protocol: 1, client: 'browser-harness', client_version: '0' });
  assert(hello && hello.pid, 'daemon still answers', hello);
  const registered = L.logCount(env.bridgeLog, 'registered the chrome provider');
  await env.relaunchChrome();
  await L.until('re-registration after relaunch', () => L.logCount(env.bridgeLog, 'registered the chrome provider') > registered, { timeout: 30000 });
  await agent.newSession('full_access', 'After relaunch');
  await ok('chrome_tab_open', { url: site.url('/small') });
  assert(/Small fixture/.test(body(await ok('chrome_read_page'))), 'works after relaunch');
});

// ---------------------------------------------------------------------------
// The side panel's chat

let side;
let chatTab;

const count = (selector) => side.eval(`document.querySelectorAll(${JSON.stringify(selector)}).length`);
const textOf = (selector) => side.eval(`[...document.querySelectorAll(${JSON.stringify(selector)})].map((e) => e.innerText).join('\\n')`);
const appears = (selector) => L.until(selector, () => count(selector));
const gone = (selector) => L.until(`no ${selector}`, async () => !(await count(selector)));

async function say(text, { queue = false } = {}) {
  await side.eval(`(() => { const p = document.getElementById('prompt'); p.value = ${JSON.stringify(text)}; p.dispatchEvent(new Event('input')); return true; })()`);
  await L.until('the send button', () => side.eval(`!document.getElementById('send').disabled`));
  // While the agent works: ⌘ or Ctrl with Enter waits, plain Enter steers.
  if (queue) await side.eval(`(() => { document.getElementById('prompt').dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', metaKey: true, bubbles: true, cancelable: true })); return true; })()`);
  else await side.click('#send');
}

const userText = (request) => {
  const message = request.messages.filter((m) => m.role === 'user').at(-1);
  return typeof message.content === 'string' ? message.content : message.content.map((part) => part.text || '').join('');
};

const sharedIds = () => worker(`chrome.storage.session.get('taskScope').then((s) => (s.taskScope?.tabs || []).map((t) => t[0]))`);

test('chat: pick a model, send with the current tab, streamed reply, tool steps collapsed', async () => {
  await agent.endTurn();
  chatTab = await worker(`chrome.windows.getLastFocused().then((w) => chrome.tabs.create({ windowId: w.id, url: ${JSON.stringify(site.url('/other'))}, active: true }))`);
  side = await L.openSidePanel(env.cdp, chatTab.windowId);
  await L.until('the tab chip', async () => /Other fixture/.test(await textOf('#chip')));
  await L.until('models', () => side.eval(`[...document.querySelectorAll('#model option')].some((o) => o.value.includes('fake-model'))`));
  assert(await count('#model optgroup[label="Fake"]') === 1, 'grouped by provider');
  await side.eval(`(() => { const s = document.getElementById('model'); s.value = JSON.stringify(['fake', 'fake-model']); s.dispatchEvent(new Event('change')); return true; })()`);
  await L.until('the model is remembered', () => worker(`chrome.storage.local.get('chatModel').then((s) => s.chatModel?.model === 'fake-model')`));
  assert(!(await sharedIds()).includes(chatTab.id), 'not shared before sending');

  await say('What is on this page?');
  const first = await env.model.next();
  const sent = userText(first.body);
  assert(sent.startsWith('What is on this page?\n\n<browser-context>'), 'the context follows the words', sent);
  assert(sent.includes(`tab_id ${chatTab.id}`) && sent.includes('title: "Other fixture"'), 'which tab', sent);
  assert(/This browser is called "[^"]+"/.test(sent), 'which browser', sent);
  // The scope is written to storage a moment after the change.
  await L.until('sending shared the tab', async () => (await sharedIds()).includes(chatTab.id));
  env.model.answer(first, toolReply('chat_1', 'chrome_get_text', { tab_id: chatTab.id }));
  const second = await env.model.next();
  assert(/Other page/.test(JSON.stringify(second.body.messages.at(-1))), 'the agent read the tab', second.body.messages.at(-1));

  // Half of the reply first: it shows before the turn ends.
  const chunk = (delta, finish) => `data: ${JSON.stringify({ choices: [{ index: 0, delta, ...(finish ? { finish_reason: finish } : {}) }] })}\n\n`;
  second.res.writeHead(200, { 'content-type': 'text/event-stream', connection: 'close' });
  second.res.write(chunk({ role: 'assistant', content: 'It is **the other' }));
  await L.until('streamed text', async () => /It is/.test(await textOf('.msg.live')));
  assert(await side.eval(`!document.getElementById('stop-turn').hidden`), 'Stop while it runs');
  second.res.end(chunk({ content: ' page**.' }) + chunk({}, 'stop') + 'data: [DONE]\n\n');
  await L.until('the reply', async () => /It is the other page\./.test(await textOf('.msg.assistant:not(.live)')));
  await L.until('the turn to end', () => side.eval(`document.getElementById('stop-turn').hidden`));
  assert(await count('.msg.assistant strong') === 1, 'markdown');
  const mine = await textOf('.msg.user');
  assert(/What is on this page\?/.test(mine) && !/browser-context/.test(mine) && /Other fixture/.test(mine), 'the context is not shown', mine);
  assert(await count('details.steps') === 1 && await count('details.steps[open]') === 0, 'steps are folded');
});

test('chat: acting on the page is not asked about; files are attached; typed values stay out of the steps', async () => {
  await worker(`chrome.tabs.update(${chatTab.id}, { url: ${JSON.stringify(site.url('/small'))} })`);
  await L.until('the chip follows the page', async () => /Small fixture/.test(await textOf('#chip')));
  const inPage = (func) => worker(`chrome.scripting.executeScript({ target: { tabId: ${chatTab.id} }, world: 'MAIN', func: () => ${func} }).then((r) => r[0].result)`);
  await side.eval(`(() => {
    const png = Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhWpBYgAAAABJRU5ErkJggg=='), (c) => c.charCodeAt(0));
    const data = new DataTransfer();
    data.items.add(new File([png], 'pasted.png', { type: 'image/png' }));
    data.items.add(new File(['hello'], 'notes.txt', { type: 'text/plain' }));
    document.getElementById('prompt').dispatchEvent(new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true }));
    return true;
  })()`);
  await L.until('both files attached', async () => await count('#files .attachment') === 2);
  assert(await count('#files img') === 1, 'a picture shows itself');
  // D1V_SHOTS=<folder> keeps pictures of the panel.
  if (process.env.D1V_SHOTS) {
    for (const scheme of ['dark', 'light']) {
      await env.cdp.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: scheme }] }, side.session);
      await env.cdp.send('Emulation.setDeviceMetricsOverride', { width: 390, height: 720, deviceScaleFactor: 2, mobile: false }, side.session);
      const shot = await env.cdp.send('Page.captureScreenshot', { format: 'png' }, side.session);
      fs.writeFileSync(`${process.env.D1V_SHOTS}/panel-${scheme}.png`, Buffer.from(shot.data, 'base64'));
    }
    await env.cdp.send('Emulation.clearDeviceMetricsOverride', {}, side.session);
  }
  await say('Press the button');
  let request = await env.model.next();
  const body = JSON.stringify(request.body.messages);
  // The scripted model cannot see pictures: the daemon says so where one would be.
  assert(/attached-files/.test(body) && /pasted\.png/.test(body) && /notes\.txt/.test(body), 'the model gets the picture and the file', body.slice(-600));
  // The model may hear before the panel has the reply to its send.
  await L.until('the tray empties once sent', async () => await count('#files .attachment') === 0);
  env.model.answer(request, toolReply('chat_2', 'chrome_find', { tab_id: chatTab.id, query: 'Press me' }));
  request = await env.model.next();
  const ref = JSON.stringify(request.body.messages.at(-1)).match(/ref=(e\d+)/)[1];
  env.model.answer(request, toolReply('chat_3', 'chrome_click', { tab_id: chatTab.id, ref }));
  request = await env.model.next();
  assert(await inPage('window.clicks') === 1, 'clicked without being asked');
  env.model.answer(request, toolReply('chat_4', 'chrome_type', { tab_id: chatTab.id, text: 'secret', ref: 'e1' }));
  request = await env.model.next();
  assert(await count('.card.approval') === 0, 'no approval cards for the browser');
  env.model.answer(request, textReply('Done.'));
  await L.until('the turn to end', () => side.eval(`document.getElementById('stop-turn').hidden`));
  const steps = await side.eval(`[...document.querySelectorAll('details.steps')].map((e) => e.textContent).join('\\n')`);
  assert(/6 characters \(hidden\)/.test(steps) && !/secret/.test(steps), 'typed values are not listed', steps);
});

test('chat: a removed chip shares nothing; queued follow-ups; Stop; new chat and history', async () => {
  await side.click('#new-chat');
  await appears('#welcome');
  await worker(`chrome.tabs.update(${chatTab.id}, { url: ${JSON.stringify(site.url('/other'))} })`);
  await L.until('the chip', async () => /Other fixture/.test(await textOf('#chip')));
  await side.click('#remove-tab');
  await appears('#add-tab');
  await say('Just a question');
  const request = await env.model.next();
  const sent = userText(request.body);
  assert(!/tab_id/.test(sent) && !/Other fixture/.test(sent), 'no tab without the chip', sent);

  await say('And after that', { queue: true });
  await appears('.queued');
  assert(/And after that/.test(await textOf('.queued')) && !/browser-context/.test(await textOf('.queued')), 'queued text');
  await side.click('.queued [data-unqueue]');
  await gone('.queued');
  await side.click('#stop-turn');
  await L.until('stopped', async () => /Stopped\./.test(await textOf('#log')));
  request.res.destroy();

  await side.click('#open-history');
  await L.until('both chats listed', async () => await count('#history [data-session]') === 2);
  await side.eval(`document.querySelectorAll('#history [data-session]')[1].click(); true`);
  await L.until('the first chat again', async () => /It is the other page\./.test(await textOf('#log')));
  assert(!/Just a question/.test(await textOf('#log')), 'only that chat');
  // The status views stay a click away.
  await side.click('#open-status');
  await side.waitText(/Bridge connected/);
  await side.click('#back');
  await appears('#prompt');
});

test('chat: a new chat on a tab a session opened keeps that session\'s permissions', async () => {
  await agent.newSession('full_access', 'Desktop task');
  await ok('chrome_tab_open', { url: site.url('/other') });
  await agent.endTurn();
  const opened = await worker(`chrome.tabs.query({ url: ${JSON.stringify(site.url('/other'))} }).then((tabs) => tabs.sort((a, b) => b.id - a.id)[0])`);
  await worker(`chrome.tabs.update(${opened.id}, { active: true }).then(() => true)`);
  await side.click('#new-chat');
  await L.until('the tab chip', async () => /Other fixture/.test(await textOf('#chip')));
  await say('Carry on here.');
  env.model.answer(await env.model.next(), textReply('Carrying on.'));
  await L.until('the reply', async () => /Carrying on\./.test(await textOf('.msg.assistant:not(.live)')));
  const { sessions } = await agent.client.call('sessions.list', {});
  const mine = sessions.filter((s) => s.cwd.endsWith('panel')).sort((a, b) => b.created_at - a.created_at)[0];
  assert(mine.preset === 'full_access', 'the permissions came along', mine);
});

test('chat: without the daemon, and without the bridge, it says what to do', async () => {
  await L.stopProcess(env.daemon.child);
  await L.until('daemon down', async () => /d1v daemon run/.test(await textOf('#banner')), { timeout: 30000 });
  assert(await side.eval(`document.getElementById('prompt').disabled`), 'no typing into nothing');
  await side.close();
  const manifest = `${env.profile}/NativeMessagingHosts/${L.HOST_NAME}.json`;
  await env.quitChrome();
  fs.renameSync(manifest, `${manifest}.off`);
  await env.relaunchChrome();
  side = await L.openPanelTab(env.cdp, 'panel.html#/');
  await L.until('bridge missing', async () => /d1v daemon chrome install/.test(await textOf('#banner')), { timeout: 30000 });
  await side.close();
  fs.renameSync(`${manifest}.off`, manifest);
});

test('after an update of D1V the unpacked extension asks to reload, once', async () => {
  // D1V's own unpacked copy, which the bridge writes its files over.
  const copy = `${env.home}/chrome/extension`;
  fs.mkdirSync(copy, { recursive: true });
  fs.writeFileSync(`${copy}/manifest.json`, '{}');
  // A new bridge, as after the daemon was replaced.
  // Only the one this Chrome started: it may be a grandchild.
  const reconnect = () => {
    const rows = execFileSync('ps', ['-axo', 'pid=,ppid=,command='], { encoding: 'utf8' })
      .split('\n').map((line) => line.trim().match(/^(\d+)\s+(\d+)\s+(.*)$/)).filter(Boolean);
    const ours = new Set([env.chrome.child.pid]);
    for (let size = 0; size !== ours.size;) {
      size = ours.size;
      for (const [, pid, parent] of rows) if (ours.has(Number(parent))) ours.add(Number(pid));
    }
    const bridges = rows.filter(([, pid, , command]) => ours.has(Number(pid)) && command.includes('daemon chrome-bridge'));
    assert(bridges.length, 'no bridge to restart', rows.filter((r) => r[3].includes('chrome-bridge')).map((r) => r[0]));
    for (const [, pid] of bridges) process.kill(Number(pid), 'SIGTERM');
  };
  const seen = () => worker(`chrome.storage.local.get('extensionBuild').then((s) => s.extensionBuild)`).catch(() => null);
  await env.quitChrome();
  await env.relaunchChrome();
  await L.until('the first build is remembered', seen, { timeout: 20000 });
  // Counted instead of done: Chrome does not restart an extension loaded from the
  // command line after a reload.
  await worker(`(globalThis.reloads = 0, chrome.runtime.reload = () => { globalThis.reloads += 1; }, true)`);
  await worker(`chrome.storage.local.set({ extensionBuild: 'older' })`);
  reconnect();
  await L.until('the reload', () => worker('globalThis.reloads === 1'), { timeout: 45000 });
  assert(fs.readFileSync(`${copy}/manifest.json`, 'utf8').includes('"key"'), 'the copy was brought up to date');
  const build = await seen();
  assert(build && build !== 'older', 'the new build is remembered', build);
  const starts = () => fs.readFileSync(env.bridgeLog, 'utf8').split('chrome bridge starting').length - 1;
  const before = starts();
  reconnect();
  await L.until('another bridge', () => starts() > before, { timeout: 45000 });
  await L.sleep(1500);
  assert(await worker('globalThis.reloads === 1'), 'the same build does not reload again');
});

// ---------------------------------------------------------------------------

const started = Date.now();
try {
  env = await L.startEnvironment();
  agent = env.agent;
  site = env.site;
  for (const { name, fn } of tests) {
    // The first tab test opens the tab the others work in.
    if (only && !name.includes(only) && !name.startsWith('tab_open puts')) continue;
    const t0 = Date.now();
    try {
      await fn();
      results.push({ name, status: 'PASS', ms: Date.now() - t0 });
      console.log(`PASS  ${name} (${Date.now() - t0} ms)`);
    } catch (error) {
      results.push({ name, status: 'FAIL', ms: Date.now() - t0, detail: `${error.message}${error.detail ? `\n${error.detail}` : ''}` });
      console.log(`FAIL  ${name}\n      ${error.message}${error.detail ? `\n      ${String(error.detail).split('\n').slice(0, 30).join('\n      ')}` : ''}`);
      if (error.stack && !error.detail) console.log(error.stack.split('\n').slice(1, 4).join('\n'));
      // A failed call may leave the model request unanswered: start clean.
      try {
        await agent.newSession('full_access', 'Browser harness');
      } catch (_) { /* best effort */ }
    }
  }
} catch (error) {
  console.error('harness error:', error);
  results.push({ name: 'harness', status: 'FAIL', detail: String(error) });
} finally {
  for (const note of results.filter((r) => r.status === 'NOTE')) console.log(`NOTE${note.name}${note.detail ? `: ${note.detail}` : ''}`);
  if (env) await env.stop();
}
const failed = results.filter((r) => r.status === 'FAIL');
console.log(`\n${results.filter((r) => r.status === 'PASS').length} passed, ${failed.length} failed in ${Math.round((Date.now() - started) / 1000)} s (${env?.mode || 'headless'}); logs in ${env?.base}`);
process.exit(failed.length ? 1 : 0);
