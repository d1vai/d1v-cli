// A computer whose connection goes silent (no pings) is treated as gone.
// HOST_STALE_MS is lowered to 1000 ms so the test runs quickly.
import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import type { Server } from 'node:http';
import {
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
} from './helpers.ts';

const { server: backend } = startBackend();
let stopWorker: () => Promise<void>;
let port = 0;

before(async () => {
  const backendPort = await listen(backend);
  ({ port, stop: stopWorker } = await startRelay({
    BACKEND_URL: `http://127.0.0.1:${backendPort}`,
    HOST_STALE_MS: '1000',
  }));
});

after(async () => {
  await closeAllSockets();
  await stopWorker?.();
  await new Promise<void>((resolve) => (backend as Server).close(() => resolve()));
});

async function register(label: string, host: ReturnType<typeof makeHost>): Promise<string> {
  const res = await fetch(`http://127.0.0.1:${port}/v1/hosts`, {
    method: 'POST',
    headers: { ...bearer(user(label)), 'content-type': 'application/json' },
    body: JSON.stringify({ host_id: host.hostId, name: 'Mac', platform: 'macos', public_key: host.publicKey }),
  });
  assert.equal(res.status, 200);
  return ((await res.json()) as { host_token: string }).host_token;
}

async function listed(label: string, hostId: string): Promise<{ online: boolean; last_seen_at: number }> {
  const res = await fetch(`http://127.0.0.1:${port}/v1/hosts`, { headers: bearer(user(label)) });
  const hosts = ((await res.json()) as { hosts: Array<{ host_id: string; online: boolean; last_seen_at: number }> }).hosts;
  return hosts.find((h) => h.host_id === hostId)!;
}

test('a computer that stops answering pings goes offline and its phones are closed', async () => {
  const label = 'stale1';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connect(port, '/v1/host', bearer(token));
  await computer.json(); // devices frame
  const connectedAt = Date.now();
  const phone = await connect(port, `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, bearer(user(label)));
  await computer.json(); // open

  await new Promise((r) => setTimeout(r, 1500));

  const entry = await listed(label, host.hostId);
  assert.equal(entry.online, false);
  // last_seen_at is the connection time, since no ping was ever received
  assert.ok(Math.abs(entry.last_seen_at - connectedAt) < 1000, 'last_seen_at should be the connection time');
  assert.equal(await computer.closeCode(), 1001);
  assert.equal(await phone.closeCode(), 4410);

  const late = await refusal(port, `/v1/client?host_id=${host.hostId}&device_id=${deviceId()}`, bearer(user(label)));
  assert.equal(late.status, 503);
  assert.equal(late.body.error, 'host_offline');
});

test('regular pings keep a computer online, and it goes offline once they stop', async () => {
  const label = 'stale2';
  const host = makeHost();
  const token = await register(label, host);
  const computer = await connect(port, '/v1/host', bearer(token));
  await computer.json();

  for (let i = 0; i < 8; i++) {
    computer.ws.send('ping');
    assert.equal(await computer.next(), 'pong');
    await new Promise((r) => setTimeout(r, 300));
  }
  assert.equal((await listed(label, host.hostId)).online, true, 'pinging computer stays online');

  await new Promise((r) => setTimeout(r, 1500));
  assert.equal((await listed(label, host.hostId)).online, false, 'silent computer goes offline');
});
