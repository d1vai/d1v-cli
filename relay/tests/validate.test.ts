import { test } from 'node:test';
import assert from 'node:assert/strict';
import { cleanName, decodePublicKey, hostIdForKey, newHostToken, parseHostToken, constantTimeEqual } from '../src/validate.ts';

test('cleanName removes control characters, trims and cuts by character', () => {
  assert.equal(cleanName('  a\u0007b\n  '), 'ab');
  assert.equal(Array.from(cleanName('é'.repeat(100))!).length, 80);
  assert.equal(cleanName(42), null);
  // Surrogate pairs are not split
  assert.equal(Array.from(cleanName('😀'.repeat(81))!).length, 80);
});

test('decodePublicKey accepts only canonical base64 of 32 bytes', () => {
  const good = Buffer.alloc(32, 7).toString('base64');
  assert.equal(decodePublicKey(good)?.length, 32);
  assert.equal(decodePublicKey(Buffer.alloc(31, 7).toString('base64')), null);
  assert.equal(decodePublicKey(Buffer.alloc(33, 7).toString('base64')), null);
  assert.equal(decodePublicKey(good.replace(/=$/, '')), null);
  assert.equal(decodePublicKey(good.slice(0, -2) + 'B='), null, 'non-canonical trailing bits');
  assert.equal(decodePublicKey(null), null);
});

test('host id is the first 32 hex of SHA-256 of the key', async () => {
  const key = Buffer.alloc(32, 1);
  const id = await hostIdForKey(new Uint8Array(key));
  assert.match(id, /^[0-9a-f]{32}$/);
  assert.equal(id, (await hostIdForKey(new Uint8Array(key))));
});

test('host tokens round-trip through the parser', () => {
  const host = 'a'.repeat(32);
  const token = newHostToken('acct-1', host);
  assert.deepEqual(parseHostToken(token), { accountId: 'acct-1', hostId: host });
  assert.equal(parseHostToken('hst_acct_' + host + '_short'), null);
  assert.equal(parseHostToken('hst_acct_' + 'A'.repeat(32) + '_' + 'a'.repeat(43)), null);
});

test('constantTimeEqual compares strings of equal length', () => {
  assert.equal(constantTimeEqual('abc', 'abc'), true);
  assert.equal(constantTimeEqual('abc', 'abd'), false);
  assert.equal(constantTimeEqual('abc', 'ab'), false);
});
