// The per-plan computer limit: order, pausing, the plan frame, counting and the schema migration.
import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash, randomBytes } from 'node:crypto';
import type { Server } from 'node:http';
import { fileURLToPath } from 'node:url';
import {
  accountOf,
  bearer,
  closeAllSockets,
  connect,
  deviceId,
  listen,
  makeHost,
  refusal,
  startBackend,
  startRelay,
  user,
  type Host,
  type Peer,
} from './helpers.ts';

const { server: backend, limits } = startBackend();
let stopWorker: () => Promise<void>;
let port = 0;

before(async () => {
  const backendPort = await listen(backend);
  ({ port, stop: stopWorker } = await startRelay(
    { BACKEND_URL: `http://127.0.0.1:${backendPort}` },
    fileURLToPath(new URL('./worker/entry.ts', import.meta.url)),
  ));
});

after(async () => {
  await closeAllSockets();
  await stopWorker?.();
  await new Promise<void>((resolve) => (backend as Server).close(() => resolve()));
});

/** A token the Worker has not cached, so it sees the account's current limit. */
let tokens = 0;
const fresh = (label: string) => `${user(label)}~${++tokens}`;

const enforce = (label: string, max_computers: number, plan = 'free') =>
  limits.set(label, { plan, max_computers, enforced: true });

async function api(method: string, path: string, token: string, body?: unknown) {
  const res = await fetch(`http://127.0.0.1:${port}${path}`, {
    method,
    headers: bearer(token),
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: res.status, json: (await res.json()) as Record<string, any> };
}

async function register(label: string, host: Host): Promise<string> {
  const body = { host_id: host.hostId, name: 'Mac', platform: 'macos', public_key: host.publicKey };
  const r = await api('POST', '/v1/hosts', fresh(label), body);
  assert.equal(r.status, 200, JSON.stringify(r.json));
  return r.json.host_token as string;
}

async function list(label: string) {
  const r = await api('GET', '/v1/hosts', fresh(label));
  assert.equal(r.status, 200, JSON.stringify(r.json));
  return r.json as { hosts: Array<{ host_id: string; paused: boolean }>; limit: object };
}

/** [host_id, paused] in the account's order. */
const order = async (label: string) => (await list(label)).hosts.map((h) => [h.host_id, h.paused]);

const clientPath = (host: Host) => `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`;
const phoneOf = (label: string, host: Host) => connect(port, clientPath(host), bearer(fresh(label)));

/** A connected computer with its device list already read. */
async function computerOf(token: string): Promise<Peer> {
  const peer = await connect(port, '/v1/host', bearer(token));
  assert.equal((await peer.json()).t, 'devices');
  return peer;
}

const plan = (paused: boolean, max_computers = 1, name = 'free') => ({ t: 'plan', paused, plan: name, max_computers });

async function assertPausedClose(phone: Peer) {
  assert.equal(await phone.closeCode(), 4402);
  const { _closeMessage } = phone.ws as unknown as { _closeMessage: Buffer };
  assert.equal(_closeMessage.toString(), 'host_paused');
}

test('a limit that is not enforced pauses nothing', async () => {
  const label = 'observed';
  limits.set(label, { plan: 'free', max_computers: 1, enforced: false });
  const [a, b] = [makeHost(), makeHost()];
  await register(label, a);
  const computer = await computerOf(await register(label, b));
  assert.deepEqual(await computer.json(), plan(false));
  const listed = await list(label);
  assert.deepEqual(listed.limit, { plan: 'free', max_computers: 1, enforced: false });
  assert.deepEqual(listed.hosts.map((h) => h.paused), [false, false]);
  await phoneOf(label, b);
  assert.equal((await computer.json()).t, 'open');
});

test('computers over an enforced limit are refused with 402, before 503', async () => {
  const label = 'over';
  enforce(label, 1);
  const [a, b] = [makeHost(), makeHost()];
  await register(label, a);
  const tokenB = await register(label, b);
  assert.deepEqual(await order(label), [[a.hostId, false], [b.hostId, true]]);

  const statusOf = async (host: Host) => {
    const r = await refusal(port, clientPath(host), bearer(fresh(label)));
    return [r.status, r.body.error];
  };
  assert.deepEqual(await statusOf(makeHost()), [404, 'unknown_host']);
  assert.deepEqual(await statusOf(a), [503, 'host_offline']);
  assert.deepEqual(await statusOf(b), [402, 'host_paused']);

  // A paused computer still connects, and is told
  const computer = await computerOf(tokenB);
  assert.deepEqual(await computer.json(), plan(true));
  assert.deepEqual(await statusOf(b), [402, 'host_paused']);
});

test('use puts a computer first: the other one is paused and its phones closed with 4402', async () => {
  const label = 'use';
  enforce(label, 1);
  const [a, b] = [makeHost(), makeHost()];
  const computerA = await computerOf(await register(label, a));
  const computerB = await computerOf(await register(label, b));
  assert.deepEqual(await computerA.json(), plan(false));
  assert.deepEqual(await computerB.json(), plan(true));
  const phone = await phoneOf(label, a);
  const { c } = await computerA.json();

  assert.equal((await api('POST', `/v1/hosts/${makeHost().hostId}/use`, fresh(label))).status, 404);
  const used = await api('POST', `/v1/hosts/${b.hostId}/use`, fresh(label));
  assert.deepEqual([used.status, used.json], [200, {}]);
  assert.deepEqual(await computerA.json(), plan(true));
  assert.deepEqual(await computerA.json(), { t: 'close', c });
  assert.deepEqual(await computerB.json(), plan(false));
  await assertPausedClose(phone);
  assert.deepEqual(await order(label), [[b.hostId, false], [a.hostId, true]]);

  // Nothing changed for either computer, so no frame is repeated
  await api('POST', `/v1/hosts/${b.hostId}/use`, fresh(label));
  await list(label);
  await computerA.noFrame();
  await computerB.noFrame();
});

test('use needs a user token', async () => {
  const label = 'useauth';
  const host = makeHost();
  const token = await register(label, host);
  assert.equal((await api('POST', `/v1/hosts/${host.hostId}/use`, token)).status, 401);
});

test('registering again keeps the place', async () => {
  const label = 'again';
  enforce(label, 2);
  const [a, b, c] = [makeHost(), makeHost(), makeHost()];
  for (const h of [a, b, c]) await register(label, h);
  await register(label, a);
  await register(label, c);
  assert.deepEqual(await order(label), [[a.hostId, false], [b.hostId, false], [c.hostId, true]]);
});

test('an upgrade undoes the pause and a downgrade closes phones, told by any user request', async () => {
  const label = 'upgrade';
  enforce(label, 1);
  const [a, b] = [makeHost(), makeHost()];
  await register(label, a);
  const computer = await computerOf(await register(label, b));
  assert.deepEqual(await computer.json(), plan(true));

  enforce(label, 3, 'build');
  await list(label);
  assert.deepEqual(await computer.json(), plan(false, 3, 'build'));
  const phone = await phoneOf(label, b);
  const { c } = await computer.json();

  // The plan ends; a phone asking for another computer brings the news
  enforce(label, 1);
  await refusal(port, clientPath(a), bearer(fresh(label)));
  assert.deepEqual(await computer.json(), plan(true));
  assert.deepEqual(await computer.json(), { t: 'close', c });
  await assertPausedClose(phone);
  await computer.noFrame();
});

test('deleting an active computer activates the next one, also with a host token', async () => {
  const label = 'remove';
  enforce(label, 1);
  const [a, b, c] = [makeHost(), makeHost(), makeHost()];
  await register(label, a);
  const tokenB = await register(label, b);
  const computerC = await computerOf(await register(label, c));
  const computerB = await computerOf(tokenB);
  assert.deepEqual(await computerC.json(), plan(true));
  assert.deepEqual(await computerB.json(), plan(true));

  assert.equal((await api('DELETE', `/v1/hosts/${a.hostId}`, fresh(label))).status, 200);
  assert.deepEqual(await computerB.json(), plan(false));
  await computerC.noFrame();

  assert.equal((await api('DELETE', `/v1/hosts/${b.hostId}`, tokenB)).status, 200);
  assert.equal(await computerB.closeCode(), 4403);
  assert.deepEqual(await computerC.json(), plan(false));
});

test('a malformed limit means the backend cannot answer', async () => {
  const good = { plan: 'free', max_computers: 1, enforced: true };
  const bad = [
    {},
    { ...good, plan: 'Free Plan' },
    { ...good, plan: 'x'.repeat(33) },
    { ...good, max_computers: 0 },
    { ...good, max_computers: 1.5 },
    { ...good, max_computers: '1' },
    { ...good, enforced: 'true' },
  ];
  for (const limit of bad) {
    limits.set('malformed', limit);
    const r = await api('GET', '/v1/hosts', fresh('malformed'));
    assert.deepEqual([r.status, r.json.error], [502, 'backend_unavailable'], JSON.stringify(limit));
  }
});

test('computers are counted after changes and otherwise once a day', async () => {
  const label = 'counted';
  const points = async () => (await api('GET', `/test/points?account=${accountOf(label)}`, 'none')).json;
  const point = (mode: string, ...doubles: number[]) => ({
    indexes: [accountOf(label)],
    blobs: ['free', mode],
    doubles,
  });

  await list(label);
  await list(label);
  assert.deepEqual(await points(), [point('observed', 0, 1, 0)]);

  enforce(label, 1);
  const [a, b] = [makeHost(), makeHost()];
  await register(label, a);
  const tokenB = await register(label, b);
  await list(label);
  await api('PUT', `/v1/devices/${deviceId()}`, fresh(label), { name: 'x', platform: 'ios', model: '' });
  await api('DELETE', `/v1/hosts/${b.hostId}`, tokenB);
  assert.deepEqual((await points()).slice(1), [
    point('enforced', 1, 1, 0),
    point('enforced', 2, 1, 1),
    point('enforced', 1, 1, 0),
  ]);
});

test('a failing dataset changes nothing else', async () => {
  const label = 'boom';
  const host = makeHost();
  await register(label, host);
  assert.equal((await list(label)).hosts.length, 1);
});

test('a hosts table from before the limit is migrated in registration order', async () => {
  const label = 'legacy';
  const account = accountOf(label);
  const [older, newer] = [makeHost(), makeHost()];
  const token = `hst_${account}_${newer.hostId}_${randomBytes(32).toString('base64url')}`;
  const row = (h: Host, created_at: number, hostToken: string) => ({
    host_id: h.hostId,
    public_key: h.publicKey,
    token_hash: createHash('sha256').update(hostToken).digest('hex'),
    created_at,
  });
  await list(label); // creates the object
  const seeded = await fetch(`http://127.0.0.1:${port}/test/legacy?account=${account}`, {
    method: 'POST',
    body: JSON.stringify([row(newer, 2000, token), row(older, 1000, 'unused')]),
  });
  assert.equal(seeded.status, 200);

  enforce(label, 1);
  assert.deepEqual(await order(label), [[older.hostId, false], [newer.hostId, true]]);
  const computer = await computerOf(token);
  assert.deepEqual(await computer.json(), plan(true));
  const added = makeHost();
  await register(label, added);
  assert.deepEqual(await order(label), [[older.hostId, false], [newer.hostId, true], [added.hostId, true]]);
});
