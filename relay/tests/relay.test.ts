// Runs the real Worker (unstable_startWorker), a stand-in backend and real WebSocket clients.
import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import type { Server } from 'node:http';
import {
  accountOf,
  bearer,
  closeAllSockets,
  connect,
  connectComputer,
  deviceId,
  listen,
  makeHost,
  refusal,
  startBackend,
  startRelay,
  user,
  type Host,
} from './helpers.ts';

const { server: backend, hits } = startBackend();
let stopWorker: () => Promise<void>;
let port = 0;

before(async () => {
  const backendPort = await listen(backend);
  ({ port, stop: stopWorker } = await startRelay({ BACKEND_URL: `http://127.0.0.1:${backendPort}` }));
});

after(async () => {
  await closeAllSockets();
  await stopWorker?.();
  await new Promise<void>((resolve) => (backend as Server).close(() => resolve()));
});

async function api(method: string, path: string, token?: string, body?: unknown) {
  const headers: Record<string, string> = token ? bearer(token) : {};
  let payload: string | undefined;
  if (body !== undefined) {
    headers['content-type'] = 'application/json';
    payload = typeof body === 'string' ? body : JSON.stringify(body);
  }
  const res = await fetch(`http://127.0.0.1:${port}${path}`, { method, headers, body: payload });
  const text = await res.text();
  let json: Record<string, any> = {};
  try {
    json = JSON.parse(text);
  } catch {
    json = { raw: text };
  }
  return { status: res.status, json };
}

/** Registers a computer with a user token and returns its host_token. */
async function register(label: string, host: Host, name = 'Mac'): Promise<string> {
  const r = await api('POST', '/v1/hosts', user(label), {
    host_id: host.hostId,
    name,
    platform: 'macos',
    public_key: host.publicKey,
  });
  assert.equal(r.status, 200, JSON.stringify(r.json));
  return r.json.host_token as string;
}

const connectHost = (token: string) => connectComputer(port, token);
const connectPhone = (label: string, host: Host, device: string) =>
  connect(port, `/v1/client?host_id=${host.hostId}&device_id=${device}`, bearer(user(label)));

async function listHosts(label: string): Promise<Array<Record<string, any>>> {
  const r = await api('GET', '/v1/hosts', user(label));
  assert.equal(r.status, 200);
  return r.json.hosts;
}

test('backend answers decide between 401 (refused) and 502 (unavailable)', async () => {
  const refused = [401, 403, 302];
  const unavailable = [404, 429, 500, 503];
  for (const code of refused) {
    const r = await api('GET', '/v1/hosts', `status-${code}-x`);
    assert.equal(r.status, 401, `backend ${code}`);
    assert.equal(r.json.error, 'unauthorized', `backend ${code}`);
  }
  for (const code of unavailable) {
    const r = await api('GET', '/v1/hosts', `status-${code}-x`);
    assert.equal(r.status, 502, `backend ${code}`);
    assert.equal(r.json.error, 'backend_unavailable', `backend ${code}`);
  }
});

test('health is open to everyone', async () => {
  const r = await api('GET', '/health');
  assert.equal(r.status, 200);
  assert.deepEqual(r.json, { ok: true });
});

test('user token refusals', async () => {
  const cases: Array<[string, string | undefined]> = [
    ['no header', undefined],
    ['not a bearer header', 'Basic abc'],
    ['bogus token', 'bogus'],
    ['backend says code 7', 'code-x'],
    ['host token on a user route', 'hst_x_y_z'],
  ];
  for (const [name, token] of cases) {
    const r = await api('GET', '/v1/hosts', token);
    assert.equal(r.status, 401, name);
    assert.equal(r.json.error, 'unauthorized', name);
  }
  // A token in the query string does not count
  const q = await fetch(`http://127.0.0.1:${port}/v1/hosts?access_token=ok-querycase`);
  assert.equal(q.status, 401);
  assert.equal(hits.get('ok-querycase') ?? 0, 0, 'backend must not be asked about a query token');
});

test('register returns a host token and cleans the name', async () => {
  const host = makeHost();
  const r = await api('POST', '/v1/hosts', user('reg'), {
    host_id: host.hostId,
    name: '  Mac\u0007Book\u0000  ',
    platform: 'macos',
    public_key: host.publicKey,
  });
  assert.equal(r.status, 200);
  assert.equal(r.json.account_id, accountOf('reg'));
  const re = new RegExp(`^hst_${accountOf('reg')}_${host.hostId}_[A-Za-z0-9_-]{43}$`);
  assert.match(r.json.host_token, re);

  const long = makeHost();
  await register('reg', long, 'x'.repeat(100));
  const hosts = await listHosts('reg');
  const mine = hosts.find((h) => h.host_id === host.hostId)!;
  assert.equal(mine.name, 'MacBook');
  assert.equal(mine.platform, 'macos');
  assert.equal(mine.public_key, host.publicKey);
  assert.equal(hosts.find((h) => h.host_id === long.hostId)!.name.length, 80);
});

test('register refuses bad bodies', async () => {
  const good = makeHost();
  const base = { host_id: good.hostId, name: 'Mac', platform: 'macos', public_key: good.publicKey };
  const bad: Array<[string, unknown]> = [
    ['not JSON', '{nope'],
    ['an array', [1]],
    ['short key', { ...base, public_key: good.publicKey.slice(4) }],
    ['key of the wrong length', { ...base, public_key: Buffer.alloc(31, 1).toString('base64') }],
    ['host_id does not match key', { ...base, host_id: makeHost().hostId }],
    ['upper-case host_id', { ...base, host_id: good.hostId.toUpperCase() }],
    ['empty name', { ...base, name: '\u0001  ' }],
    ['bad platform', { ...base, platform: 'Mac OS!' }],
  ];
  for (const [name, body] of bad) {
    const r = await api('POST', '/v1/hosts', user('reg'), body);
    assert.equal(r.status, 400, name);
    assert.equal(r.json.error, 'bad_request', name);
  }
});

test('list shows online only while the computer is connected', async () => {
  const host = makeHost();
  const token = await register('online', host);
  let mine = (await listHosts('online')).find((h) => h.host_id === host.hostId)!;
  assert.equal(mine.online, false);

  const peer = await connectHost(token);
  await peer.json(); // devices frame
  mine = (await listHosts('online')).find((h) => h.host_id === host.hostId)!;
  assert.equal(mine.online, true);

  peer.ws.close();
  await peer.closed;
  let offline = false;
  for (let i = 0; i < 20 && !offline; i++) {
    await new Promise((r) => setTimeout(r, 100));
    offline = (await listHosts('online')).find((h) => h.host_id === host.hostId)!.online === false;
  }
  assert.equal(offline, true, 'host should show offline after it disconnects');
});

test('computer connection needs its own host token', async () => {
  const a = makeHost();
  const b = makeHost();
  const tokenA = await register('auth', a);
  await register('auth', b);
  const secretA = tokenA.split('_')[3];
  const cases: Array<[string, string | undefined]> = [
    ['no header', undefined],
    ['user token', user('auth')],
    ['right id, wrong secret', `hst_${accountOf('auth')}_${a.hostId}_${'A'.repeat(43)}`],
    ['host B token with host A secret', `hst_${accountOf('auth')}_${b.hostId}_${secretA}`],
    ['unregistered computer', `hst_${accountOf('auth')}_${makeHost().hostId}_${'A'.repeat(43)}`],
  ];
  for (const [name, token] of cases) {
    const headers = token ? bearer(token) : {};
    const r = await refusal(port, '/v1/host', headers);
    assert.equal(r.status, 401, name);
    assert.equal(r.body.error, 'unauthorized', name);
  }
});

test('phone gets 404 for an unknown computer and 503 when it is offline', async () => {
  const host = makeHost();
  await register('offline', host);
  const unknown = await refusal(port, `/v1/client?host_id=${makeHost().hostId}&device_id=${deviceId()}`, bearer(user('offline')));
  assert.equal(unknown.status, 404);
  assert.equal(unknown.body.error, 'unknown_host');

  const off = await refusal(port, `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, bearer(user('offline')));
  assert.equal(off.status, 503);
  assert.equal(off.body.error, 'host_offline');

  const badIds = await refusal(port, `/v1/client?host_id=xyz&device_id=${deviceId()}`, bearer(user('offline')));
  assert.equal(badIds.status, 400);

  const noUpgrade = await fetch(`http://127.0.0.1:${port}/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, {
    headers: bearer(user('offline')),
  });
  assert.equal(noUpgrade.status, 400);
});

test('one account cannot reach or delete another account\'s computer', async () => {
  const host = makeHost();
  const token = await register('owner', host);
  const bobPeer = await refusal(port, `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, bearer(user('intruder')));
  assert.equal(bobPeer.status, 404);
  const del = await api('DELETE', `/v1/hosts/${host.hostId}`, user('intruder'));
  assert.equal(del.status, 404);
  assert.equal((await listHosts('intruder')).some((h) => h.host_id === host.hostId), false);
  // A computer's token works only for its own account and computer
  const wrongHost = await api('DELETE', `/v1/hosts/${makeHost().hostId}`, token);
  assert.equal(wrongHost.status, 401);
  assert.equal((await listHosts('owner')).some((h) => h.host_id === host.hostId), true);
});

test('relay both ways between a computer and two phones', async () => {
  const label = 'relay';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  assert.equal((await computer.json()).t, 'devices');

  const dA = deviceId();
  const dB = deviceId();
  const phoneA = await connectPhone(label, host, dA);
  const openA = await computer.json();
  assert.deepEqual(Object.keys(openA).sort(), ['c', 'device_id', 't']);
  assert.equal(openA.t, 'open');
  assert.equal(openA.device_id, dA);
  const cA = openA.c as string;
  assert.match(cA, /^[0-9a-f-]{36}$/);

  phoneA.ws.send('hello');
  assert.deepEqual(await computer.json(), { t: 'msg', c: cA, d: 'hello' });

  const phoneB = await connectPhone(label, host, dB);
  const openB = await computer.json();
  assert.equal(openB.t, 'open');
  const cB = openB.c as string;
  assert.notEqual(cA, cB);

  computer.ws.send(JSON.stringify({ t: 'msg', c: cA, d: 'to-A' }));
  assert.equal(await phoneA.next(), 'to-A');
  computer.ws.send(JSON.stringify({ t: 'msg', c: cB, d: 'to-B' }));
  assert.equal(await phoneB.next(), 'to-B');
  await phoneA.noFrame();

  // Phone leaves: the computer receives close
  phoneA.ws.close();
  assert.deepEqual(await computer.json(), { t: 'close', c: cA });

  // Computer closes the phone: the phone gets 4403, and the computer gets no echo
  computer.ws.send(JSON.stringify({ t: 'close', c: cB }));
  assert.equal(await phoneB.closeCode(), 4403);
  await computer.noFrame();
  computer.ws.terminate();
});

test('ping is answered by the relay and never forwarded', async () => {
  const label = 'ping';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  const phone = await connectPhone(label, host, deviceId());
  await computer.json(); // open

  phone.ws.send('ping');
  assert.equal(await phone.next(), 'pong');
  computer.ws.send('ping');
  assert.equal(await computer.next(), 'pong');
  await computer.noFrame();
  await phone.noFrame();
});

test('the computer may only write to phones attached to it', async () => {
  const label = 'cross';
  const h1 = makeHost();
  const h2 = makeHost();
  const t1 = await register(label, h1);
  const t2 = await register(label, h2);
  const c1 = await connectHost(t1);
  const c2 = await connectHost(t2);
  await c1.json();
  await c2.json();
  const phone = await connectPhone(label, h1, deviceId());
  const conn = (await c1.json()).c as string;

  c2.ws.send(JSON.stringify({ t: 'msg', c: conn, d: 'evil' }));
  c2.ws.send(JSON.stringify({ t: 'close', c: conn }));
  await phone.noFrame();
  assert.equal(phone.ws.readyState, 1, 'phone must stay connected');

  c1.ws.send(JSON.stringify({ t: 'msg', c: randomUUID(), d: 'nobody' }));
  c1.ws.send(JSON.stringify({ t: 'close', c: randomUUID() }));
  await c1.noFrame();
  assert.equal(c1.ws.readyState, 1, 'unknown connections are ignored');
  c1.ws.terminate();
  c2.ws.terminate();
});

test('a computer that sends a malformed frame is closed with 1008', async () => {
  const label = 'badframe';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  computer.ws.send('not json');
  assert.equal(await computer.closeCode(), 1008);

  const second = await connectHost(token);
  await second.json();
  second.ws.send(JSON.stringify({ t: 'msg', c: randomUUID() }));
  assert.equal(await second.closeCode(), 1008);
});

test('oversized messages close with 1009', async () => {
  const label = 'big';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  const phone = await connectPhone(label, host, deviceId());
  await computer.json();

  phone.ws.send('x'.repeat(130 * 1024));
  assert.equal(await phone.closeCode(), 1009);

  computer.ws.send(JSON.stringify({ t: 'msg', c: randomUUID(), d: 'x'.repeat(130 * 1024) }));
  assert.equal(await computer.closeCode(), 1009);
});

test('a newer computer connection replaces the older one', async () => {
  const label = 'replace';
  const host = makeHost();
  const token = await register(label, host);
  const first = await connectHost(token);
  await first.json();
  const phone = await connectPhone(label, host, deviceId());
  await first.json();

  const second = await connectHost(token);
  assert.equal((await second.json()).t, 'devices');
  assert.equal(await first.closeCode(), 4409);
  assert.equal(await phone.closeCode(), 4410);

  const phone2 = await connectPhone(label, host, deviceId());
  assert.equal((await second.json()).t, 'open');
  phone2.ws.send('still here');
  assert.equal((await second.json()).d, 'still here');
  assert.equal((await listHosts(label)).find((h) => h.host_id === host.hostId)!.online, true);
  second.ws.terminate();
});

test('when the computer goes away its phones get 4410', async () => {
  const label = 'gone';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  const phone = await connectPhone(label, host, deviceId());
  await computer.json();
  computer.ws.close();
  assert.equal(await phone.closeCode(), 4410);
});

test('a phone that drops without a close frame is reported to the computer like a close', async () => {
  const label = 'phoneleave';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  const phone = await connectPhone(label, host, deviceId());
  const conn = (await computer.json()).c as string;
  phone.ws.terminate();
  assert.deepEqual(await computer.json(), { t: 'close', c: conn });
  computer.ws.terminate();
});

test('devices are pushed to the computer on change, and sign-out closes the phone', async () => {
  const label = 'devices';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  assert.deepEqual(await computer.json(), { t: 'devices', devices: [] });

  const device = deviceId();
  const put = await api('PUT', `/v1/devices/${device}`, user(label), { name: 'iPhone', platform: 'ios', model: 'iPhone 17' });
  assert.equal(put.status, 200);
  const pushed = await computer.json();
  assert.equal(pushed.t, 'devices');
  assert.equal(pushed.devices.length, 1);
  assert.equal(pushed.devices[0].device_id, device);
  assert.equal(pushed.devices[0].name, 'iPhone');
  assert.equal(pushed.devices[0].model, 'iPhone 17');

  const phone = await connectPhone(label, host, device);
  await computer.json(); // open
  const del = await api('DELETE', `/v1/devices/${device}`, user(label));
  assert.equal(del.status, 200);
  assert.equal(await phone.closeCode(), 4403);
  assert.deepEqual(await computer.json(), { t: 'devices', devices: [] });
  computer.ws.terminate();
});

test('re-registering replaces the token and closes the old connection', async () => {
  const label = 'rereg';
  const host = makeHost();
  const oldToken = await register(label, host);
  const computer = await connectHost(oldToken);
  await computer.json();
  const newToken = await register(label, host);
  assert.notEqual(newToken, oldToken);
  assert.equal(await computer.closeCode(), 4403);
  const r = await refusal(port, '/v1/host', bearer(oldToken));
  assert.equal(r.status, 401);
  const again = await connectHost(newToken);
  assert.equal((await again.json()).t, 'devices');
  again.ws.terminate();
});

test('delete by the user or by the computer itself closes it with 4403', async () => {
  const label = 'delete';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  const phone = await connectPhone(label, host, deviceId());
  await computer.json();

  const del = await api('DELETE', `/v1/hosts/${host.hostId}`, user(label));
  assert.equal(del.status, 200);
  assert.deepEqual(del.json, {});
  assert.equal(await computer.closeCode(), 4403);
  assert.equal(await phone.closeCode(), 4410);
  assert.equal((await listHosts(label)).length, 0);
  const gone = await refusal(port, `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, bearer(user(label)));
  assert.equal(gone.body.error, 'unknown_host');

  const other = makeHost();
  const otherToken = await register(label, other);
  const self = await api('DELETE', `/v1/hosts/${other.hostId}`, otherToken);
  assert.equal(self.status, 200);
  assert.equal((await listHosts(label)).length, 0);
});

test('the user token is checked once per minute, and only successes are cached', async () => {
  const label = 'cache';
  await api('GET', '/v1/hosts', user(label));
  await api('GET', '/v1/hosts', user(label));
  await api('GET', '/v1/hosts', user(label));
  assert.equal(hits.get(user(label)), 1);
  await api('GET', '/v1/hosts', 'code-cache');
  await api('GET', '/v1/hosts', 'code-cache');
  assert.equal(hits.get('code-cache'), 2, 'refusals are not cached');
});

test('device sign-in validates and the device list is capped at 32', async () => {
  const label = 'devlimit';
  const bad = await api('PUT', `/v1/devices/${deviceId()}`, user(label), { name: '', platform: 'ios', model: '' });
  assert.equal(bad.status, 400);
  const badId = await api('PUT', '/v1/devices/NOT-HEX', user(label), { name: 'x', platform: 'ios', model: '' });
  assert.equal(badId.status, 400);

  const ids = Array.from({ length: 32 }, () => deviceId());
  for (const id of ids) {
    const r = await api('PUT', `/v1/devices/${id}`, user(label), { name: 'phone', platform: 'ios', model: '' });
    assert.equal(r.status, 200);
  }
  const extra = await api('PUT', `/v1/devices/${deviceId()}`, user(label), { name: 'phone', platform: 'ios', model: '' });
  assert.equal(extra.status, 429);
  assert.equal(extra.json.error, 'too_many');
  const update = await api('PUT', `/v1/devices/${ids[0]}`, user(label), { name: 'renamed', platform: 'ios', model: '' });
  assert.equal(update.status, 200);
});

test('computer list is capped at 16 and phones per computer at 16', async () => {
  const label = 'limits';
  const hosts: Host[] = [];
  for (let i = 0; i < 16; i++) {
    const h = makeHost();
    hosts.push(h);
    await register(label, h);
  }
  const h17 = makeHost();
  const r = await api('POST', '/v1/hosts', user(label), { host_id: h17.hostId, name: 'Extra', platform: 'macos', public_key: h17.publicKey });
  assert.equal(r.status, 429);
  assert.equal(r.json.error, 'too_many');

  const host = hosts[0]!;
  const token = await register(label, host);
  const computer = await connectHost(token);
  await computer.json();
  const phones = [];
  for (let i = 0; i < 16; i++) phones.push(await connectPhone(label, host, deviceId()));
  const blocked = await refusal(port, `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, bearer(user(label)));
  assert.equal(blocked.status, 429);
  assert.equal(blocked.body.error, 'too_many');
  computer.ws.terminate();
});

test('more than 60 new connections a minute per account is refused', async () => {
  const label = 'rate';
  for (let i = 0; i < 60; i++) {
    const r = await refusal(port, `/v1/client?host_id=${makeHost().hostId}&device_id=${deviceId()}`, bearer(user(label)));
    assert.equal(r.status, 404);
  }
  const limited = await refusal(port, `/v1/client?host_id=${makeHost().hostId}&device_id=${deviceId()}`, bearer(user(label)));
  assert.equal(limited.status, 429);
  assert.equal(limited.body.error, 'too_many');
});

test('unknown routes return 404 in the error shape', async () => {
  const r = await api('GET', '/v2/whatever', user('reg'));
  assert.equal(r.status, 404);
  assert.equal(r.json.error, 'not_found');
  const bad = await api('POST', '/v1/hosts', user('reg'), '');
  assert.equal(bad.status, 400);
  assert.equal(bad.json.error, 'bad_request');
});
