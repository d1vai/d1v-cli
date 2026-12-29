import assert from 'node:assert/strict';
import test from 'node:test';
import { panelRead } from '../extension/panel-read.js';

const timeout = () => Promise.reject(new Error('no answer in time'));

test('retry clears just the recovered read', async () => {
  const models = panelRead();
  const session = panelRead();
  await models.run(timeout, assert.fail);
  await session.run(timeout, assert.fail);
  assert.equal(models.error, 'no answer in time');
  const received = [];
  await models.run(() => ['local'], value => received.push(value));
  assert.deepEqual(received, [['local']]);
  assert.equal(models.error, null);
  assert.equal(session.error, 'no answer in time');
});

test('an old timeout cannot replace a successful reconnect', async () => {
  const models = panelRead();
  const old = Promise.withResolvers();
  const first = models.run(() => old.promise, assert.fail);
  models.clear();
  await models.run(() => ['local'], () => {});
  old.reject(new Error('no answer in time'));
  await first;
  assert.equal(models.error, null);
});

test('late session results after switching or disconnect are ignored', async () => {
  const session = panelRead();
  const received = [];
  const record = value => received.push(value);
  const old = Promise.withResolvers();
  const first = session.run(() => old.promise, record);
  await session.run(() => 'second', record);
  old.resolve('first');
  await first;
  const third = session.run(() => 'third', record);
  session.clear();
  await third;
  assert.deepEqual(received, ['second']);
  assert.equal(session.error, null);
});

test('only the current read may reset an archived session', async () => {
  const session = panelRead();
  let resets = 0;
  const reset = () => { resets++; return true; };
  const stale = session.run(timeout, assert.fail, reset);
  await session.run(timeout, assert.fail, reset);
  await stale;
  assert.equal(resets, 1);
  assert.equal(session.error, null);
});
