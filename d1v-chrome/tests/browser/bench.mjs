#!/usr/bin/env node
// Latency and size measurements through the real path
// scripted model -> d1vd -> bridge -> extension -> page.
//
//   node d1v-chrome/tests/browser/bench.mjs [label] [--runs 30]
//
// For every call it records:
//   daemon_ms    tool_call event -> tool_result event, both stamped by d1vd (1 ms steps)
//   client_ms    the same two events as received on the socket (sub-millisecond)
//   bridge_ms    bridge: provider.call parsed -> reply ready (from its timing log line)
//   extension_ms extension: call received -> reply posted (reported by the extension)
// Results go to <scratch>/bench-<label>.json and a table on stdout.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import * as L from './lib.mjs';

const args = process.argv.slice(2);
const label = args.find((a) => !a.startsWith('--')) || 'run';
const runs = Number(args[args.indexOf('--runs') + 1]) || 30;

const env = await L.startEnvironment();
const { agent, site, cdp } = env;
const rows = [];
const sizes = {};

function timingLines() {
  return fs.readFileSync(env.bridgeLog, 'utf8').split('\n').filter((line) => line.includes('d1v_chrome::timing'));
}

function parseTiming(line) {
  const field = (name) => {
    const match = line.match(new RegExp(`${name}=([^ ]+)`));
    return match ? match[1] : undefined;
  };
  return {
    tool: field('tool'),
    bridge: Number(field('bridge_ms')),
    extension: Number(field('extension_ms')),
    image: Number(field('image_bytes') || 0),
  };
}

/** Runs `make()` `runs` times and records the timings under `name`. */
async function measure(name, make, { warmup = 2, count = runs, before } = {}) {
  // A fresh session per measurement: a long history slows the daemon's own steps.
  await agent.newSession('full_access', `bench ${name}`);
  for (let i = 0; i < warmup; i += 1) {
    if (before) await before(i);
    await agent.call(...make(i));
  }
  const load = [os.loadavg()[0]];
  const samples = [];
  for (let i = 0; i < count; i += 1) {
    if (before) await before(i);
    const seen = timingLines().length;
    const result = await agent.call(...make(i));
    if (result.status !== 'ok') throw new Error(`${name}: ${result.output}`);
    const line = await L.until('the timing line', () => {
      const lines = timingLines();
      return lines.length > seen && lines[lines.length - 1];
    }, { timeout: 5000, every: 5 });
    const timing = parseTiming(line);
    samples.push({
      daemon: result.daemonMs, client: result.clientMs, bridge: timing.bridge, extension: timing.extension,
      output_bytes: Buffer.byteLength(result.output), image_bytes: timing.image,
    });
  }
  load.push(os.loadavg()[0]);
  const pick = (key) => L.stats(samples.map((s) => s[key]));
  const row = {
    name,
    n: samples.length,
    daemon: pick('daemon'),
    client: pick('client'),
    bridge: pick('bridge'),
    extension: pick('extension'),
    output_bytes: pick('output_bytes').median,
    image_bytes: pick('image_bytes').median,
    load,
  };
  rows.push(row);
  const f = (s) => `${s.median.toFixed(1)} / ${s.p95.toFixed(1)}`;
  console.log(`${name.padEnd(28)} n=${row.n} daemon ${f(row.daemon)}  client ${f(row.client)}  bridge ${f(row.bridge)}  ext ${f(row.extension)}  out ${row.output_bytes} B${row.image_bytes ? `  img ${row.image_bytes} B(b64)` : ''}  load ${load.map((x) => x.toFixed(1)).join('->')}`);
  return { row, samples };
}

async function stopWorker() {
  const page = await L.openExtensionPage(cdp, 'manifest.json');
  const versions = new Map();
  const off = cdp.on((m) => {
    if (m.method === 'ServiceWorker.workerVersionUpdated') for (const v of m.params.versions) versions.set(v.versionId, v);
  });
  await cdp.send('ServiceWorker.enable', {}, page.session);
  const running = await L.until('the running worker version', () =>
    [...versions.values()].find((v) => v.scriptURL === `chrome-extension://${L.EXTENSION_ID}/background.js` && v.runningStatus === 'running'));
  const starts = fs.readFileSync(env.bridgeLog, 'utf8').split('chrome bridge starting').length;
  const registered = fs.readFileSync(env.bridgeLog, 'utf8').split('registered the chrome provider').length;
  await cdp.send('ServiceWorker.stopWorker', { versionId: running.versionId }, page.session);
  off();
  await cdp.send('Target.closeTarget', { targetId: page.targetId });
  // The worker comes back (an event wakes it), starts a new bridge and registers.
  await L.until('a new bridge to register', () => {
    const log = fs.readFileSync(env.bridgeLog, 'utf8');
    return log.split('chrome bridge starting').length > starts && log.split('registered the chrome provider').length > registered;
  }, { timeout: 90000, every: 20 });
}

try {
  console.log(`machine: ${os.cpus().length} CPUs, load ${os.loadavg().map((x) => x.toFixed(2)).join(' ')}`);
  await agent.newSession('full_access', 'bench');
  const open = await agent.call('chrome_tab_open', { url: site.url('/small') });
  const tabId = Number(open.output.match(/\[tab (\d+)\]/)[1]);
  const read = await agent.call('chrome_read_page', {});
  const ref = (pattern) => read.output.match(pattern)?.[1];
  const button = ref(/button "Press me" \[ref=(e\d+)\]/);
  const notes = ref(/textbox "Notes" \[ref=(e\d+)\]/);
  await agent.call('chrome_screenshot', {});

  await measure('read_page small', () => ['chrome_read_page', {}]);
  await measure('find', () => ['chrome_find', { query: 'Press me' }]);
  await measure('click (ref)', () => ['chrome_click', { ref: button }]);
  const text = 'x'.repeat(200);
  await measure('type 200 chars (ref)', () => ['chrome_type', { ref: notes, text }]);
  await measure('evaluate', () => ['chrome_evaluate', { expression: 'document.title' }]);
  await measure('screenshot viewport @2x', () => ['chrome_screenshot', {}]);

  await agent.call('chrome_navigate', { url: site.url('/large') });
  const nodes = await agent.call('chrome_evaluate', { expression: 'document.getElementsByTagName("*").length' });
  sizes.large_dom_nodes = Number(nodes.output.match(/\n(\d+)\n/)?.[1]);
  const large = await measure('read_page large', () => ['chrome_read_page', {}]);
  const sample = await agent.call('chrome_read_page', {});
  sizes.read_page_large_bytes = Buffer.byteLength(sample.output);
  sizes.read_page_large_tokens_approx = Math.round(sample.output.length / 4);
  sizes.read_page_large_lines = sample.output.split('\n').length;
  fs.writeFileSync(path.join(L.SCRATCH, `read_page-large-${label}.txt`), sample.output);
  await measure('find (large)', () => ['chrome_find', { query: 'Buy 300' }]);
  await measure('screenshot large @2x', () => ['chrome_screenshot', {}]);
  sizes.screenshot_b64_bytes = rows.at(-1).image_bytes;
  sizes.screenshot_bytes = Math.round(rows.at(-1).image_bytes * 3 / 4);

  await agent.call('chrome_navigate', { url: site.url('/small') });
  if (process.env.D1V_HARNESS_EXTENSION === undefined) {
    // The same five actions as separate model steps and as one chrome_batch.
    await agent.newSession('full_access', 'bench batch');
    const q = (await agent.call('chrome_find', { query: 'Search here' })).output.match(/ref=(e\d+)/)[1];
    const steps = [
      ['chrome_find', { query: 'Search here' }],
      ['chrome_type', { ref: q, text: 'hello' }],
      ['chrome_press_key', { key: 'Enter' }],
      ['chrome_wait_for', { text: 'submitted:hello', timeout_ms: 3000 }],
      ['chrome_get_text', {}],
    ];
    const separate = [];
    const batched = [];
    for (let i = 0; i < runs; i += 1) {
      const t0 = performance.now();
      for (const [tool, args] of steps) await agent.call(tool, args);
      separate.push(performance.now() - t0);
      const t1 = performance.now();
      const result = await agent.call('chrome_batch', { actions: steps.map(([tool, args]) => ({ tool, arguments: args })) });
      if (result.status !== 'ok') throw new Error(result.output);
      batched.push(performance.now() - t1);
    }
    const a = L.stats(separate);
    const b = L.stats(batched);
    sizes.batch = { separate_ms: a, batch_ms: b, model_steps_separate: steps.length, model_steps_batch: 1 };
    console.log(`5 actions separately         n=${a.n} wall ${a.median.toFixed(1)} / ${a.p95.toFixed(1)} ms (5 model steps)`);
    console.log(`same 5 as one chrome_batch   n=${b.n} wall ${b.median.toFixed(1)} / ${b.p95.toFixed(1)} ms (1 model step)`);
  }
  await measure('read_page small (warm)', () => ['chrome_read_page', {}], { warmup: 1 });
  await measure('read_page small (cold, after SW stop)', () => ['chrome_read_page', {}], {
    warmup: 0, count: Math.min(runs, 30), before: stopWorker,
  });
  await measure('click (cold, after SW stop)', () => ['chrome_click', { x: 5, y: 5 }], {
    warmup: 0, count: Math.min(runs, 10), before: stopWorker,
  });
  void tabId;
  void large;
} catch (error) {
  console.error('bench failed:', error);
  process.exitCode = 1;
} finally {
  const file = path.join(L.SCRATCH, `bench-${label}.json`);
  fs.writeFileSync(file, JSON.stringify({ label, at: new Date().toISOString(), cpus: os.cpus().length, rows, sizes }, null, 2));
  console.log('sizes', JSON.stringify(sizes));
  console.log(`results: ${file}`);
  await env.stop();
}
process.exit(process.exitCode || 0);
