// Building blocks of the browser harness: a raw CDP client (Node's built-in
// WebSocket, no npm packages), the local fixture site, a scripted OpenAI-compatible
// model, a JSON-RPC client for d1vd's Unix socket, and the processes (d1vd, Chrome
// for Testing) with a throw-away home and profile.
//
// Nothing here talks to the network beyond 127.0.0.1, and nothing touches a browser
// or profile the harness did not start itself.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';

export const HERE = path.dirname(fileURLToPath(import.meta.url));
export const CRATE = path.resolve(HERE, '..', '..');
export const WORKSPACE = path.resolve(CRATE, '..');
export const EXTENSION_DIR = path.join(CRATE, 'extension');
export const EXTENSION_ID = 'pmgjgahooincifekbjadabibajipjdnc';
export const HOST_NAME = 'ai.d1v.chrome_bridge';

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export async function until(what, fn, { timeout = 15000, every = 100 } = {}) {
  const started = Date.now();
  let last;
  while (Date.now() - started < timeout) {
    try {
      last = await fn();
      if (last) return last;
    } catch (error) {
      last = error;
    }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last instanceof Error ? `: ${last.message}` : ''}`);
}

// ---------------------------------------------------------------------------
// Chrome for Testing

export function findChrome() {
  if (process.env.D1V_CHROME_BINARY) return process.env.D1V_CHROME_BINARY;
  const root = path.join(os.homedir(), 'Library', 'Caches', 'ms-playwright');
  const dirs = fs.existsSync(root)
    ? fs.readdirSync(root).filter((name) => /^chromium-\d+$/.test(name)).sort((a, b) => Number(b.split('-')[1]) - Number(a.split('-')[1]))
    : [];
  for (const dir of dirs) {
    for (const arch of ['chrome-mac-arm64', 'chrome-mac', 'chrome-mac-x64']) {
      const binary = path.join(root, dir, arch, 'Google Chrome for Testing.app', 'Contents', 'MacOS', 'Google Chrome for Testing');
      if (fs.existsSync(binary)) return binary;
    }
  }
  throw new Error('Chrome for Testing not found; set D1V_CHROME_BINARY or run `npx playwright install chromium`.');
}

/**
 * Writes the native messaging host manifest into the profile. Chrome resolves the
 * per-user host directory from its user data directory (chrome::DIR_USER_NATIVE_MESSAGING
 * = <user-data-dir>/NativeMessagingHosts on macOS and Linux), so a custom
 * --user-data-dir needs the manifest there rather than in ~/Library/Application Support.
 */
export function installHost({ profile, home, launcherDir, d1v }) {
  fs.mkdirSync(launcherDir, { recursive: true });
  // The bridge looks for other browsers' registrations under $HOME: give it an empty
  // one, so nothing of the user's own browser profiles is read.
  fs.mkdirSync(path.join(home, 'user'), { recursive: true });
  const launcher = path.join(launcherDir, 'chrome-bridge');
  fs.writeFileSync(
    launcher,
    `#!/bin/sh\n# Written by the d1v-chrome browser harness.\nHOME='${home}/user' D1V_LOCAL_HOME='${home}' D1V_CHROME_LOG=\${D1V_CHROME_LOG:-info} exec '${d1v}' daemon chrome-bridge "$@"\n`,
    { mode: 0o755 },
  );
  const dir = path.join(profile, 'NativeMessagingHosts');
  fs.mkdirSync(dir, { recursive: true });
  const manifest = {
    name: HOST_NAME,
    description: 'D1V bridge (browser harness)',
    path: launcher,
    type: 'stdio',
    allowed_origins: [`chrome-extension://${EXTENSION_ID}/`],
  };
  fs.writeFileSync(path.join(dir, `${HOST_NAME}.json`), JSON.stringify(manifest, null, 2));
  return { launcher, manifest: path.join(dir, `${HOST_NAME}.json`) };
}

export async function launchChrome({ profile, extensionDir = EXTENSION_DIR, mode = 'headless', scale = 2, extraArgs = [] }) {
  const binary = findChrome();
  fs.mkdirSync(profile, { recursive: true });
  const args = [
    `--user-data-dir=${profile}`,
    '--remote-debugging-port=0',
    `--disable-extensions-except=${extensionDir}`,
    `--load-extension=${extensionDir}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-background-networking',
    '--disable-component-update',
    '--disable-sync',
    '--metrics-recording-only',
    '--password-store=basic',
    '--use-mock-keychain',
    `--force-device-scale-factor=${scale}`,
    '--window-size=1280,800',
    ...(mode === 'headless' ? ['--headless=new'] : ['--window-position=-3000,-3000']),
    ...extraArgs,
    'about:blank',
  ];
  const child = spawn(binary, args, { stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr += chunk;
    if (stderr.length > 200000) stderr = stderr.slice(-100000);
  });
  const portFile = path.join(profile, 'DevToolsActivePort');
  const text = await until('DevToolsActivePort', () => {
    if (child.exitCode !== null) throw new Error(`Chrome exited (${child.exitCode}): ${stderr.slice(-2000)}`);
    return fs.existsSync(portFile) && fs.readFileSync(portFile, 'utf8').includes('\n') && fs.readFileSync(portFile, 'utf8');
  }, { timeout: 30000 });
  const [port, wsPath] = text.trim().split('\n');
  const cdp = await CDP.connect(`ws://127.0.0.1:${port}${wsPath}`);
  return { child, cdp, binary, stderr: () => stderr };
}

export async function stopProcess(child, signal = 'SIGTERM', timeout = 10000) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  const exited = new Promise((resolve) => child.once('exit', resolve));
  child.kill(signal);
  const done = await Promise.race([exited.then(() => true), sleep(timeout).then(() => false)]);
  if (!done) {
    child.kill('SIGKILL');
    await exited;
  }
}

// ---------------------------------------------------------------------------
// CDP over WebSocket (flattened sessions)

export class CDP {
  static async connect(url) {
    const ws = new WebSocket(url);
    await new Promise((resolve, reject) => {
      ws.addEventListener('open', resolve, { once: true });
      ws.addEventListener('error', () => reject(new Error(`cannot connect to ${url}`)), { once: true });
    });
    return new CDP(ws);
  }

  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
    ws.addEventListener('message', (event) => {
      const message = JSON.parse(event.data);
      if (message.id && this.pending.has(message.id)) {
        const { resolve, reject, method } = this.pending.get(message.id);
        this.pending.delete(message.id);
        if (message.error) reject(new Error(`${method}: ${message.error.message}`));
        else resolve(message.result);
      } else if (message.method) {
        for (const listener of this.listeners) listener(message);
      }
    });
    ws.addEventListener('close', () => {
      for (const { reject, method } of this.pending.values()) reject(new Error(`${method}: connection closed`));
      this.pending.clear();
    });
  }

  send(method, params = {}, sessionId) {
    const id = this.nextId++;
    const message = { id, method, params };
    if (sessionId) message.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.ws.send(JSON.stringify(message));
    });
  }

  on(listener) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  waitFor(pred, timeout = 15000, what = 'a CDP event') {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        off();
        reject(new Error(`timed out waiting for ${what}`));
      }, timeout);
      const off = this.on((message) => {
        if (pred(message)) {
          clearTimeout(timer);
          off();
          resolve(message);
        }
      });
    });
  }

  close() {
    try {
      this.ws.close();
    } catch (_) { /* already closed */ }
  }

  async targets() {
    return (await this.send('Target.getTargets')).targetInfos;
  }

  async attach(targetId) {
    return (await this.send('Target.attachToTarget', { targetId, flatten: true })).sessionId;
  }

  /** Evaluates `expression` in a session; returns the value or throws the exception. */
  async evaluate(sessionId, expression, { userGesture = false, timeout = 15000 } = {}) {
    const reply = await this.send('Runtime.evaluate', {
      expression, awaitPromise: true, returnByValue: true, userGesture, timeout,
    }, sessionId);
    if (reply.exceptionDetails) {
      const details = reply.exceptionDetails;
      throw new Error(`evaluate: ${details.exception?.description || details.text}`);
    }
    return reply.result.value;
  }
}

// ---------------------------------------------------------------------------
// Fixture site

function largePage(count) {
  // ~count DOM nodes: a nav, a long list of articles with links, buttons and inputs,
  // a hidden block (must be dropped) and wrapper divs (should collapse).
  const parts = ['<!doctype html><html><head><title>Large fixture</title></head><body>',
    '<header><nav aria-label="Main"><a href="/small">Home</a> <a href="/other">Other</a></nav></header><main>',
    '<div style="display:none" id="hidden-block">' + '<p>hidden text</p>'.repeat(50) + '</div>'];
  let nodes = 0;
  let i = 0;
  while (nodes < count) {
    parts.push(
      `<div class="card"><div class="inner"><h3>Item ${i}</h3><p>Description of item ${i} with <b>bold</b> text and <a href="/item/${i}">a link ${i}</a>.</p>` +
      `<div class="row"><button data-i="${i}">Buy ${i}</button><input aria-label="Qty ${i}" value="1"></div></div></div>`,
    );
    nodes += 12;
    i += 1;
  }
  parts.push('</main><footer>end of large page</footer></body></html>');
  return parts.join('\n');
}

const SMALL = `<!doctype html><html><head><title>Small fixture</title>
<style>body{font:16px system-ui;margin:20px} #spacer{height:2000px}</style></head><body>
<h1>Small fixture</h1>
<nav aria-label="Main"><a href="/other">Other page</a></nav>
<form id="f" onsubmit="event.preventDefault(); document.getElementById('out').textContent = 'submitted:' + document.getElementById('q').value;">
  <label for="q">Search</label> <input id="q" name="q" placeholder="Search here">
  <label for="pw">Password</label> <input id="pw" type="password">
  <label for="pw2">PIN</label> <input id="pw2" autocomplete="current-password">
  <textarea id="notes" aria-label="Notes"></textarea>
  <button id="submit" type="submit">Go</button>
  <button id="go" type="button" onclick="document.getElementById('out').textContent = 'clicked:' + (++window.clicks)">Press me</button>
</form>
<p id="out">idle</p>
<p id="keys">keys:</p>
<div id="later"></div>
<div id="spacer"></div>
<p id="bottom">Bottom of the page</p>
<script>
  window.clicks = 0;
  document.addEventListener('keydown', (e) => { document.getElementById('keys').textContent += ' ' + e.key; });
  console.log('fixture loaded', 42);
  console.warn('a warning');
  console.error('an error');
  fetch('/api/data?x=1').then((r) => r.json()).then((d) => console.info('api', d.value));
  fetch('/api/missing');
  setTimeout(() => { document.getElementById('later').innerHTML = '<span class="late">Arrived later</span>'; }, 800);
</script>
</body></html>`;

export async function startFixtureSite() {
  const large = largePage(6600); // about 5,000 elements
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://x');
    const send = (status, type, body) => {
      res.writeHead(status, { 'content-type': type, 'cache-control': 'no-store' });
      res.end(body);
    };
    if (url.pathname === '/small' || url.pathname === '/') return send(200, 'text/html', SMALL);
    if (url.pathname === '/large') return send(200, 'text/html', large);
    if (url.pathname === '/other') return send(200, 'text/html', '<!doctype html><title>Other fixture</title><h1>Other page</h1><a href="/small">Back</a>');
    if (url.pathname === '/slow') {
      return setTimeout(() => send(200, 'text/html', '<!doctype html><title>Slow</title><p>slow page</p>'), Number(url.searchParams.get('ms') || 3000));
    }
    if (url.pathname === '/api/data') return send(200, 'application/json', JSON.stringify({ value: 7 }));
    if (url.pathname.startsWith('/item/')) return send(200, 'text/html', `<!doctype html><title>${url.pathname}</title><p>item</p>`);
    return send(404, 'text/plain', 'not found');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;
  return { server, port, url: (p) => `http://127.0.0.1:${port}${p}`, other: (p) => `http://localhost:${port}${p}`, largeHtml: large };
}

// ---------------------------------------------------------------------------
// Scripted model: every request waits until the driver says what to answer.

function sse(chunks) {
  return chunks.map((chunk) => `data: ${JSON.stringify(chunk)}\n\n`).join('') + 'data: [DONE]\n\n';
}

export function toolReply(callId, name, args) {
  return sse([
    { choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: callId, type: 'function', function: { name, arguments: JSON.stringify(args) } }] } }] },
    { choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 10, completion_tokens: 5 } },
  ]);
}

export function textReply(text) {
  return sse([
    { choices: [{ index: 0, delta: { role: 'assistant', content: text } }] },
    { choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5 } },
  ]);
}

export async function startFakeModel() {
  const waiting = []; // { body, res }
  const waiters = [];
  const requests = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (chunk) => chunks.push(chunk));
    req.on('end', () => {
      let body = null;
      try {
        body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      } catch (_) { /* not JSON */ }
      // Title generation and other side requests (no tools) get a plain answer.
      if (!body || !Array.isArray(body.tools) || body.tools.length === 0) {
        res.writeHead(200, { 'content-type': 'text/event-stream', connection: 'close' });
        res.end(textReply('Browser harness'));
        return;
      }
      requests.push(body);
      const entry = { body, res };
      const waiter = waiters.shift();
      if (waiter) waiter(entry);
      else waiting.push(entry);
    });
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    server,
    port: server.address().port,
    requests,
    /** The next model request (a step of a running turn). */
    next(timeout = 20000) {
      const ready = waiting.shift();
      if (ready) return Promise.resolve(ready);
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          const i = waiters.indexOf(done);
          if (i >= 0) waiters.splice(i, 1);
          reject(new Error('no model request in time'));
        }, timeout);
        const done = (entry) => {
          clearTimeout(timer);
          resolve(entry);
        };
        waiters.push(done);
      });
    },
    hasWaiting: () => waiting.length > 0,
    answer(entry, text) {
      entry.res.writeHead(200, { 'content-type': 'text/event-stream', connection: 'close' });
      entry.res.end(text);
    },
  };
}

// ---------------------------------------------------------------------------
// d1vd

export async function startDaemon({ home, modelPort, d1vd, env = {} }) {
  fs.mkdirSync(home, { recursive: true });
  fs.writeFileSync(path.join(home, 'providers.json'), JSON.stringify({
    default: 'fake',
    profiles: [{ id: 'fake', name: 'Fake', base_url: `http://127.0.0.1:${modelPort}/v1`, api_key: 'k', models: ['fake-model'] }],
  }));
  const log = fs.openSync(path.join(home, 'd1vd.log'), 'a');
  // An empty home and a bare PATH: listing models also asks the coding agents installed on
  // this Mac, which must not find the user's sign-ins or keys.
  const userHome = path.join(home, 'user');
  fs.mkdirSync(userHome, { recursive: true });
  const child = spawn(d1vd, [], {
    env: { HOME: userHome, PATH: '/usr/bin:/bin', TMPDIR: os.tmpdir(), D1V_LOCAL_HOME: home, D1V_LOCAL_MODEL: 'fake-model', RUST_LOG: 'info', ...env },
    stdio: ['ignore', log, log],
  });
  const socket = await until('the d1vd socket', () => {
    if (child.exitCode !== null) throw new Error(`d1vd exited (${child.exitCode}); see ${home}/d1vd.log`);
    const found = findSocket(home);
    return found && found;
  }, { timeout: 20000 });
  return { child, socket, home };
}

function findSocket(home) {
  const stack = [home];
  while (stack.length) {
    const dir = stack.pop();
    let entries = [];
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch (_) {
      continue;
    }
    for (const entry of entries) {
      const full = path.join(dir, entry.name);
      if (entry.isSocket()) return full;
      if (entry.isDirectory()) stack.push(full);
    }
  }
  return null;
}

export class DaemonClient {
  static async connect(socket) {
    const sock = net.connect(socket);
    await new Promise((resolve, reject) => {
      sock.once('connect', resolve);
      sock.once('error', reject);
    });
    const client = new DaemonClient(sock);
    await client.call('hello', { protocol: 1, client: 'browser-harness', client_version: '0' });
    return client;
  }

  constructor(sock) {
    this.sock = sock;
    this.nextId = 1;
    this.pending = new Map();
    this.events = [];
    this.eventWaiters = [];
    let buffer = '';
    sock.on('data', (chunk) => {
      const now = performance.now();
      buffer += chunk.toString('utf8');
      let nl;
      while ((nl = buffer.indexOf('\n')) >= 0) {
        const line = buffer.slice(0, nl);
        buffer = buffer.slice(nl + 1);
        if (!line.trim()) continue;
        const frame = JSON.parse(line);
        if (frame.method === 'event') {
          const event = { ...frame.params, received: now };
          this.events.push(event);
          for (const waiter of [...this.eventWaiters]) waiter(event);
        } else if (frame.id !== undefined && this.pending.has(frame.id)) {
          const { resolve, reject } = this.pending.get(frame.id);
          this.pending.delete(frame.id);
          if (frame.error) reject(Object.assign(new Error(frame.error.message), { rpc: frame.error }));
          else resolve(frame.result);
        }
      }
    });
  }

  call(method, params = {}) {
    const id = this.nextId++;
    this.sock.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`${method} timed out`));
      }, 20000);
      this.pending.set(id, {
        resolve: (v) => { clearTimeout(timer); resolve(v); },
        reject: (e) => { clearTimeout(timer); reject(e); },
      });
    });
  }

  /** The first event (from index `from` on) matching `pred`. */
  event(pred, { from = 0, timeout = 60000, what = 'an event' } = {}) {
    const found = this.events.slice(from).find(pred);
    if (found) return Promise.resolve(found);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.eventWaiters = this.eventWaiters.filter((w) => w !== waiter);
        reject(new Error(`timed out waiting for ${what}`));
      }, timeout);
      const waiter = (event) => {
        if (pred(event)) {
          clearTimeout(timer);
          this.eventWaiters = this.eventWaiters.filter((w) => w !== waiter);
          resolve(event);
        }
      };
      this.eventWaiters.push(waiter);
    });
  }

  close() {
    this.sock.destroy();
  }
}

/**
 * Plays the model: each `call` answers the waiting model request with one tool call
 * and returns the tool result the daemon reports, with timings.
 */
export class Agent {
  constructor({ client, model, cwd }) {
    this.client = client;
    this.model = model;
    this.cwd = cwd;
    this.session = null;
    this.pendingRequest = null;
    this.steps = 0;
    this.seq = 0;
    this.onApproval = null; // async (event) => decision | { decision, feedback }
  }

  async newSession(preset = 'full_access', title = 'Browser harness') {
    if (this.pendingRequest) await this.endTurn();
    const session = await this.client.call('sessions.create', { cwd: this.cwd, title, preset });
    this.session = session.id;
    await this.client.call('events.subscribe', { session_id: this.session });
    this.steps = 0;
    return this.session;
  }

  async startTurn() {
    const from = this.client.events.length;
    await this.client.call('sessions.send', { session_id: this.session, text: 'Use the browser.' });
    this.pendingRequest = await this.model.next();
    this.turnFrom = from;
  }

  async endTurn(text = 'Done.') {
    if (!this.pendingRequest) return;
    const from = this.client.events.length;
    this.model.answer(this.pendingRequest, textReply(text));
    this.pendingRequest = null;
    await this.client.event((e) => e.session_id === this.session && e.type === 'turn_finished', { from, what: 'turn_finished' });
  }

  /** Runs one tool through model -> daemon -> bridge -> extension -> page. */
  async call(tool, args = {}, { timeout = 130000 } = {}) {
    if (!this.pendingRequest) await this.startTurn();
    if (this.steps >= 150) {
      // Well below the daemon's step limit per turn.
      await this.endTurn();
      await this.startTurn();
      this.steps = 0;
    }
    const callId = `call_${++this.seq}`;
    const from = this.client.events.length;
    const request = this.pendingRequest;
    this.pendingRequest = null;
    const sentAt = performance.now();
    this.model.answer(request, toolReply(callId, tool, args));
    this.steps += 1;
    const mine = (e) => e.session_id === this.session && e.call_id === callId;
    const started = await this.client.event((e) => mine(e) && e.type === 'tool_call', { from, timeout, what: `${tool} tool_call` });
    let approval = null;
    const resultPromise = this.client.event((e) => mine(e) && e.type === 'tool_result', { from, timeout, what: `${tool} tool_result` });
    if (this.onApproval) {
      const approvalPromise = this.client.event(
        (e) => e.session_id === this.session && e.type === 'approval_requested' && e.approval?.call_id === callId,
        { from, timeout, what: 'approval' },
      ).catch(() => null);
      const first = await Promise.race([resultPromise.then(() => null), approvalPromise]);
      if (first) {
        approval = first;
        // A decision, or { decision, feedback }. A rejection without feedback ends the turn,
        // so scenarios that go on after a rejection give one.
        const answer = await this.onApproval(first);
        const { decision, feedback } = typeof answer === 'string' ? { decision: answer } : answer;
        await this.client.call('approvals.respond', {
          session_id: this.session, approval_id: first.approval.id, decision, ...(feedback ? { feedback } : {}),
        });
      }
    }
    const result = await resultPromise;
    // The turn goes on: the next model request carries this result.
    this.pendingRequest = await this.model.next(timeout);
    return {
      tool,
      status: result.status,
      output: result.output,
      approval,
      daemonMs: result.at - started.at,
      clientMs: result.received - started.received,
      totalMs: result.received - sentAt,
      lastModelRequest: this.pendingRequest.body,
    };
  }
}

// ---------------------------------------------------------------------------
// Stats

export function stats(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const at = (q) => sorted[Math.min(sorted.length - 1, Math.max(0, Math.ceil(q * sorted.length) - 1))];
  return {
    n: sorted.length,
    median: sorted.length ? at(0.5) : NaN,
    p95: sorted.length ? at(0.95) : NaN,
    min: sorted[0],
    max: sorted[sorted.length - 1],
  };
}

// ---------------------------------------------------------------------------
// The whole environment

export const SCRATCH = process.env.D1V_HARNESS_DIR ||
  path.join(os.tmpdir(), 'd1v-chrome-harness');

/**
 * Fixture site, scripted model, d1vd and Chrome with the extension and the host
 * manifest, all under a fresh directory. `stop()` kills only what it started.
 */
export async function startEnvironment({
  mode = process.env.D1V_HARNESS_MODE || 'headless',
  scale = 2,
  grantSites = ['http://127.0.0.1/*'],
  log = console.log,
} = {}) {
  // Short names: the daemon socket path must fit in sockaddr_un (104 bytes on macOS).
  fs.mkdirSync(SCRATCH, { recursive: true });
  const base = fs.mkdtempSync(path.join(SCRATCH, 'r'));
  const home = path.join(base, 'h');
  const profile = path.join(base, 'profile');
  const project = path.join(base, 'project');
  fs.mkdirSync(project, { recursive: true });
  const bin = path.join(WORKSPACE, 'target', 'debug');
  for (const name of ['d1v', 'd1vd']) {
    if (!fs.existsSync(path.join(bin, name))) {
      throw new Error(`${path.join(bin, name)} is missing: run \`cargo build -p d1v-cli -p d1v-daemon\` first.`);
    }
  }
  const site = await startFixtureSite();
  const model = await startFakeModel();
  const daemon = await startDaemon({ home, modelPort: model.port, d1vd: path.join(bin, 'd1vd') });
  installHost({ profile, home, launcherDir: path.join(base, 'launcher'), d1v: path.join(bin, 'd1v') });
  const extensionDir = copyExtension(path.join(base, 'ext'), grantSites);
  const chrome = await launchChrome({
    profile, extensionDir, mode, scale,
    // No request leaves the machine: every host but the fixture site fails to resolve.
    extraArgs: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost'],
  });
  // Whatever happens to this process (an error, Ctrl-C, a closed pipe), the browser
  // and the daemon it started go with it.
  const killAll = () => {
    for (const child of [env?.chrome?.child ?? chrome.child, daemon.child]) {
      if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
    }
  };
  process.once('exit', killAll);
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGPIPE']) {
    process.once(signal, () => {
      killAll();
      process.exit(130);
    });
  }
  // Node ignores SIGPIPE: a closed stdout (`| head`) shows up as an EPIPE error.
  process.stdout.once('error', () => {
    killAll();
    process.exit(1);
  });
  let env = null;
  const bridgeLog = path.join(home, 'logs', 'chrome-bridge.log');
  await until('the bridge registering with d1vd', () =>
    fs.existsSync(bridgeLog) && fs.readFileSync(bridgeLog, 'utf8').includes('registered the chrome provider'), { timeout: 20000 });
  const client = await DaemonClient.connect(daemon.socket);
  const agent = new Agent({ client, model, cwd: fs.realpathSync(project) });
  log(`environment: ${base} (${mode}, Chrome ${chrome.binary.match(/chromium-\d+/)?.[0] || ''})`);
  env = {
    base, home, profile, project, site, model, daemon, chrome, client, agent, bridgeLog, mode, extensionDir,
    cdp: chrome.cdp,
    /** Chrome quits (SIGTERM, as when the user quits it). */
    async quitChrome() {
      env.cdp.close();
      await stopProcess(env.chrome.child);
    },
    /** Starts Chrome again on the same profile. */
    async relaunchChrome() {
      if (env.chrome.child.exitCode === null && env.chrome.child.signalCode === null) await env.quitChrome();
      fs.rmSync(path.join(profile, 'DevToolsActivePort'), { force: true });
      env.chrome = await launchChrome({
        profile, extensionDir, mode, scale,
        extraArgs: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost'],
      });
      env.cdp = env.chrome.cdp;
    },
    async stop() {
      client.close();
      env.cdp.close();
      await stopProcess(env.chrome.child);
      await stopProcess(daemon.child);
      site.server.close();
      model.server.close();
    },
  };
  return env;
}

/**
 * A copy of the extension whose manifest also lists `grantSites` as required host
 * permissions. Chrome cannot grant an optional host permission without a click on its
 * own prompt (chrome.permissions.request shows a browser dialog that CDP cannot
 * reach), so the harness starts with those sites in the state a click on "Allow"
 * leaves them in. The `key`, and so the extension id, is unchanged.
 */
export function copyExtension(target, grantSites) {
  // D1V_HARNESS_EXTENSION: another build of the extension, e.g. an older one to compare.
  fs.cpSync(process.env.D1V_HARNESS_EXTENSION || EXTENSION_DIR, target, { recursive: true });
  const file = path.join(target, 'manifest.json');
  const manifest = JSON.parse(fs.readFileSync(file, 'utf8'));
  // Start from a narrowed "Site access", so the flow for asking for a site is exercised.
  if (grantSites.length) {
    manifest.optional_host_permissions = manifest.host_permissions;
    manifest.host_permissions = grantSites;
  }
  fs.writeFileSync(file, JSON.stringify(manifest, null, 2));
  return target;
}

/** The extension's service worker target, if it is running. */
export async function workerTarget(cdp) {
  return (await cdp.targets()).find((t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${EXTENSION_ID}/`));
}

/** Evaluates in the extension's service worker (attaching to it). */
export async function inWorker(cdp, expression, options) {
  const target = await until('the extension service worker', () => workerTarget(cdp));
  const session = await cdp.attach(target.targetId);
  try {
    return await cdp.evaluate(session, expression, options);
  } finally {
    await cdp.send('Target.detachFromTarget', { sessionId: session }).catch(() => {});
  }
}

/** Opens an extension page (popup.html) as a tab and returns { targetId, session }. */
export async function openExtensionPage(cdp, page = 'popup.html') {
  const { targetId } = await cdp.send('Target.createTarget', { url: `chrome-extension://${EXTENSION_ID}/${page}` });
  const session = await cdp.attach(targetId);
  await until('the extension page to load', async () =>
    (await cdp.evaluate(session, 'document.readyState')) === 'complete');
  return { targetId, session };
}

/**
 * Opens the real action popup (chrome.action.openPopup from the worker) and attaches
 * to it. Returns { targetId, session, text(), click(id) }.
 */
export async function openPopup(cdp) {
  const result = await inWorker(cdp, `chrome.action.openPopup().then(() => 'ok', (e) => e.message)`);
  if (result !== 'ok') throw new Error(`openPopup: ${result}`);
  const target = await until('the popup target', async () =>
    (await cdp.targets()).find((t) => t.url === `chrome-extension://${EXTENSION_ID}/popup.html`));
  const session = await cdp.attach(target.targetId);
  await until('the popup to render', async () =>
    !/starting/.test(await cdp.evaluate(session, 'document.body.innerText')) &&
    (await cdp.evaluate(session, `document.getElementById('bridge-text').textContent`)) !== '');
  return {
    targetId: target.targetId,
    session,
    text: () => cdp.evaluate(session, 'document.body.innerText'),
    click: (id) => cdp.evaluate(session, `document.getElementById(${JSON.stringify(id)}).click()`),
    eval: (expression, options) => cdp.evaluate(session, expression, options),
    close: () => cdp.send('Target.closeTarget', { targetId: target.targetId }).catch(() => {}),
  };
}

/** Counts lines of the bridge log containing `text`. */
export function logCount(file, text) {
  return fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split(text).length - 1 : 0;
}

/**
 * Stops the extension's service worker the way Chrome does when it is idle
 * (CDP ServiceWorker.stopWorker, from an extension page) and waits until a worker
 * is running again and a new bridge has registered with d1vd. Returns the
 * milliseconds from the stop to the new registration.
 */
export async function stopWorker(env) {
  const { cdp } = env;
  const page = await openExtensionPage(cdp, 'manifest.json');
  const versions = new Map();
  // A stopped worker can be woken again at once: remember that it stopped at all.
  const stopped = new Set();
  const off = cdp.on((m) => {
    if (m.method !== 'ServiceWorker.workerVersionUpdated') return;
    for (const v of m.params.versions) {
      versions.set(v.versionId, v);
      if (v.runningStatus === 'stopped') stopped.add(v.versionId);
    }
  });
  await cdp.send('ServiceWorker.enable', {}, page.session);
  const script = `chrome-extension://${EXTENSION_ID}/background.js`;
  const running = await until('the running worker version', () =>
    [...versions.values()].find((v) => v.scriptURL === script && v.runningStatus === 'running'));
  const starts = logCount(env.bridgeLog, 'chrome bridge starting');
  const registered = logCount(env.bridgeLog, 'registered the chrome provider');
  const started = performance.now();
  await cdp.send('ServiceWorker.stopWorker', { versionId: running.versionId }, page.session);
  await until('the worker to stop', () => stopped.has(running.versionId), { every: 5 });
  off();
  await cdp.send('Target.closeTarget', { targetId: page.targetId });
  await until('a new bridge to register', () =>
    logCount(env.bridgeLog, 'chrome bridge starting') > starts &&
    logCount(env.bridgeLog, 'registered the chrome provider') > registered, { timeout: 90000, every: 10 });
  return performance.now() - started;
}

/**
 * Opens an extension page by URL in a tab (the side panel itself cannot be driven
 * headlessly) and returns helpers bound to it.
 */
export async function openPanelTab(cdp, page = 'panel.html#/status') {
  const { targetId, session } = await openExtensionPage(cdp, page);
  await until('the panel to render', async () => cdp.evaluate(session, `!!document.querySelector('#app header') && !document.getElementById('starting')`));
  return panelApi(cdp, targetId, session);
}

/**
 * Opens the real side panel of the focused window, whose current tab stays the one the
 * user is looking at. `sidePanel.open` needs a user gesture, so a click in an extension
 * page makes it.
 */
export async function openSidePanel(cdp, windowId) {
  const opener = await openExtensionPage(cdp, 'manifest.json');
  await cdp.evaluate(opener.session, `chrome.sidePanel.open({ windowId: ${windowId} })`, { userGesture: true });
  await cdp.send('Target.closeTarget', { targetId: opener.targetId });
  const target = await until('the side panel target', async () =>
    (await cdp.targets()).find((t) => t.url.startsWith(`chrome-extension://${EXTENSION_ID}/panel.html`)));
  const session = await cdp.attach(target.targetId);
  await until('the chat to render', () => cdp.evaluate(session, `!!document.getElementById('prompt')`));
  return panelApi(cdp, target.targetId, session);
}

function panelApi(cdp, targetId, session) {
  const api = {
    targetId,
    session,
    eval: (expression, options) => cdp.evaluate(session, expression, options),
    text: () => cdp.evaluate(session, 'document.getElementById("app").innerText'),
    click: (selector) => cdp.evaluate(session, `(() => { const el = document.querySelector(${JSON.stringify(selector)}); if (!el) throw new Error('no ${selector.replace(/'/g, '')}'); el.click(); return true; })()`, { userGesture: true }),
    go: (hash) => cdp.evaluate(session, `location.hash = ${JSON.stringify(hash)}; true`),
    waitText: (pattern, what = String(pattern)) => until(`panel text ${what}`, async () => pattern.test(await api.text())),
    close: () => cdp.send('Target.closeTarget', { targetId }).catch(() => {}),
  };
  return api;
}
