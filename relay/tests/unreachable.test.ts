// The relay with a backend that is not listening at all.
import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { closeAllSockets, freePort, startRelay } from './helpers.ts';

let stopWorker: () => Promise<void>;
let port = 0;

before(async () => {
  const deadPort = await freePort(); // nothing listens on this port any more
  ({ port, stop: stopWorker } = await startRelay({ BACKEND_URL: `http://127.0.0.1:${deadPort}` }));
});

after(async () => {
  await closeAllSockets();
  await stopWorker?.();
});

test('an unreachable backend gives 502 backend_unavailable, not 401', async () => {
  const res = await fetch(`http://127.0.0.1:${port}/v1/hosts`, {
    headers: { authorization: 'Bearer ok-anyone' },
  });
  assert.equal(res.status, 502);
  assert.equal(((await res.json()) as { error: string }).error, 'backend_unavailable');
});

test('health still answers when the backend is down', async () => {
  const res = await fetch(`http://127.0.0.1:${port}/health`);
  assert.equal(res.status, 200);
});
