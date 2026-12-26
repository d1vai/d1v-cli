// The Cloud Computer relay Worker: checks identity, picks the account's Durable Object,
// and forwards requests. The contract is d1v-cli/docs/local-daemon/remote-control.md, section 2.
import type { AccountRelay } from './relay.ts';
import {
  ApiError,
  checkDeviceBody,
  checkHostBody,
  errorResponse,
  isAccountId,
  isHex32,
  isRecord,
  jsonResponse,
  newHostToken,
  parseHostToken,
  parseLimit,
  sha256Hex,
  type Caller,
} from './validate.ts';

export { AccountRelay } from './relay.ts';

export interface Env {
  RELAY: DurableObjectNamespace<AccountRelay>;
  BACKEND_URL: string;
  /** Analytics Engine dataset for counting computers per account. */
  STATS?: AnalyticsEngineDataset;
  /** Optional override of the stale-computer threshold in milliseconds (tests). */
  HOST_STALE_MS?: string;
}

const TOKEN_CACHE_TTL_MS = 60_000;
// While the plan limit applies, someone who just upgraded is waiting for it to show.
const ENFORCED_CACHE_TTL_MS = 10_000;
const TOKEN_CACHE_MAX = 1000;
const BODY_MAX_CHARS = 4096;

// Positive user-token answers, keyed by the token's SHA-256. Refusals are never cached.
const tokenCache = new Map<string, { caller: Caller; expires: number }>();

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    try {
      return await route(request, env);
    } catch (err) {
      if (err instanceof ApiError) return errorResponse(err.status, err.code, err.message);
      // Error details are not logged, so tokens and frames cannot leak
      return errorResponse(500, 'internal', 'Something went wrong. Try again.');
    }
  },
} satisfies ExportedHandler<Env>;

async function route(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  const path = url.pathname;
  const method = request.method;

  if (path === '/health' && method === 'GET') return jsonResponse({ ok: true });
  if (path === '/v1/hosts' && method === 'POST') return registerHost(request, env);
  if (path === '/v1/hosts' && method === 'GET') return listHosts(request, env);
  if (path === '/v1/host' && method === 'GET') return hostSocket(request, env);
  if (path === '/v1/client' && method === 'GET') return clientSocket(request, env, url);

  const hostMatch = /^\/v1\/hosts\/([^/]+)$/.exec(path);
  if (hostMatch && method === 'DELETE') return deleteHost(request, env, hostMatch[1]!);

  const useMatch = /^\/v1\/hosts\/([^/]+)\/use$/.exec(path);
  if (useMatch && method === 'POST') return useHost(request, env, useMatch[1]!);

  const deviceMatch = /^\/v1\/devices\/([^/]+)$/.exec(path);
  if (deviceMatch && method === 'PUT') return putDevice(request, env, deviceMatch[1]!);
  if (deviceMatch && method === 'DELETE') return deleteDevice(request, env, deviceMatch[1]!);

  return errorResponse(404, 'not_found', 'No such route.');
}

async function registerHost(request: Request, env: Env): Promise<Response> {
  const caller = await identify(request, env);
  const { accountId } = caller;
  const input = await checkHostBody(await jsonBody(request));
  const token = newHostToken(accountId, input.hostId);
  const out = await relayFor(env, accountId).registerHost(caller, {
    hostId: input.hostId,
    name: input.name,
    platform: input.platform,
    publicKey: input.publicKey,
    tokenHash: await sha256Hex(token),
  });
  if (!out.ok) return errorResponse(out.status, out.code, out.message);
  return jsonResponse({ host_token: token, account_id: accountId });
}

async function listHosts(request: Request, env: Env): Promise<Response> {
  const caller = await identify(request, env);
  return jsonResponse(await relayFor(env, caller.accountId).listHosts(caller));
}

async function useHost(request: Request, env: Env, hostId: string): Promise<Response> {
  if (!isHex32(hostId)) throw new ApiError(400, 'bad_request', 'host_id must be 32 lowercase hex characters.');
  const caller = await identify(request, env);
  const out = await relayFor(env, caller.accountId).useHost(caller, hostId);
  if (!out.ok) return errorResponse(out.status, out.code, out.message);
  return jsonResponse({});
}

/** DELETE /v1/hosts/{id}: a user token, or that computer's own host token. */
async function deleteHost(request: Request, env: Env, hostId: string): Promise<Response> {
  if (!isHex32(hostId)) throw new ApiError(400, 'bad_request', 'host_id must be 32 lowercase hex characters.');
  const token = bearer(request);
  let accountId: string;
  let auth: Caller | { hostToken: string };
  if (token.startsWith('hst_')) {
    const parsed = parseHostToken(token);
    if (!parsed || parsed.hostId !== hostId) throw new ApiError(401, 'unauthorized', 'The host token is not valid.');
    accountId = parsed.accountId;
    auth = { hostToken: token };
  } else {
    auth = await identify(request, env);
    accountId = auth.accountId;
  }
  const out = await relayFor(env, accountId).deleteHost(hostId, auth);
  if (!out.ok) return errorResponse(out.status, out.code, out.message);
  return jsonResponse({});
}

async function putDevice(request: Request, env: Env, deviceId: string): Promise<Response> {
  if (!isHex32(deviceId)) throw new ApiError(400, 'bad_request', 'device_id must be 32 lowercase hex characters.');
  const caller = await identify(request, env);
  const out = await relayFor(env, caller.accountId).putDevice(caller, deviceId, checkDeviceBody(await jsonBody(request)));
  if (!out.ok) return errorResponse(out.status, out.code, out.message);
  return jsonResponse({});
}

async function deleteDevice(request: Request, env: Env, deviceId: string): Promise<Response> {
  if (!isHex32(deviceId)) throw new ApiError(400, 'bad_request', 'device_id must be 32 lowercase hex characters.');
  const caller = await identify(request, env);
  const out = await relayFor(env, caller.accountId).deleteDevice(caller, deviceId);
  if (!out.ok) return errorResponse(out.status, out.code, out.message);
  return jsonResponse({});
}

/** GET /v1/host: computer connection. The account comes from the token's account_id; the object checks the secret. */
async function hostSocket(request: Request, env: Env): Promise<Response> {
  requireUpgrade(request);
  const token = bearer(request);
  const parsed = parseHostToken(token);
  if (!parsed) throw new ApiError(401, 'unauthorized', 'The host token is not valid.');
  return relayFor(env, parsed.accountId).fetch(
    internalRequest('/internal/host', {
      'x-relay-host-id': parsed.hostId,
      'x-relay-host-token': token,
    }),
  );
}

/** GET /v1/client: phone connection. The account comes only from the user token. */
async function clientSocket(request: Request, env: Env, url: URL): Promise<Response> {
  requireUpgrade(request);
  const hostId = url.searchParams.get('host_id') ?? '';
  const deviceId = url.searchParams.get('device_id') ?? '';
  if (!isHex32(hostId) || !isHex32(deviceId)) {
    throw new ApiError(400, 'bad_request', 'host_id and device_id must be 32 lowercase hex characters.');
  }
  const caller = await identify(request, env);
  return relayFor(env, caller.accountId).fetch(
    internalRequest('/internal/client', {
      'x-relay-caller': JSON.stringify(caller),
      'x-relay-host-id': hostId,
      'x-relay-device-id': deviceId,
    }),
  );
}

// ---- Identity ----

function bearer(request: Request): string {
  const m = /^bearer\s+(\S{1,4096})$/i.exec(request.headers.get('authorization') ?? '');
  if (!m) throw new ApiError(401, 'unauthorized', 'Send your D1V sign-in token as a Bearer token.');
  return m[1]!;
}

/** User token to account and limit. Reads the Authorization header only, never the query string. */
async function identify(request: Request, env: Env): Promise<Caller> {
  const token = bearer(request);
  if (token.startsWith('hst_')) {
    throw new ApiError(401, 'unauthorized', 'This route needs your D1V sign-in token.');
  }
  const key = await sha256Hex(token);
  const cached = cacheGet(key);
  if (cached) return cached;
  const caller = await askBackend(token, env);
  cachePut(key, caller);
  return caller;
}

async function askBackend(token: string, env: Env): Promise<Caller> {
  let res: Response;
  try {
    res = await fetch(new URL('/api/user/cloud-computer', env.BACKEND_URL), {
      headers: { authorization: `Bearer ${token}` },
      // Do not follow redirects: the token must never reach another host
      redirect: 'manual',
      signal: AbortSignal.timeout(5000),
    });
  } catch {
    throw new ApiError(502, 'backend_unavailable', 'Could not check your sign-in right now. Try again.');
  }
  // Redirects (not followed) and 401/403 mean the token is refused.
  if (res.status === 401 || res.status === 403 || (res.status >= 300 && res.status < 400)) {
    throw new ApiError(401, 'unauthorized', 'Sign in to D1V again.');
  }
  // Anything else (404, 429, 5xx) means the backend cannot answer: the user is not signed out.
  if (res.status !== 200) {
    throw new ApiError(502, 'backend_unavailable', 'Could not check your sign-in right now. Try again.');
  }

  let body: unknown;
  try {
    body = await res.json();
  } catch {
    throw new ApiError(502, 'backend_unavailable', 'Could not check your sign-in right now. Try again.');
  }
  const code = isRecord(body) ? body.code : undefined;
  if (code !== 0 && code !== 200) throw new ApiError(401, 'unauthorized', 'Sign in to D1V again.');
  const data = isRecord(body) ? body.data : undefined;
  const id = isRecord(data) ? data.id : undefined;
  const accountId = typeof id === 'number' ? String(id) : typeof id === 'string' ? id : '';
  const limit = isRecord(data) ? parseLimit(data) : null;
  if (!isAccountId(accountId) || !limit) {
    throw new ApiError(502, 'backend_unavailable', 'Could not check your sign-in right now. Try again.');
  }
  return { accountId, limit };
}

function cacheGet(key: string): Caller | undefined {
  const hit = tokenCache.get(key);
  if (!hit) return undefined;
  if (hit.expires <= Date.now()) {
    tokenCache.delete(key);
    return undefined;
  }
  return hit.caller;
}

function cachePut(key: string, caller: Caller): void {
  const now = Date.now();
  if (tokenCache.size >= TOKEN_CACHE_MAX) {
    for (const [k, v] of tokenCache) if (v.expires <= now) tokenCache.delete(k);
  }
  while (tokenCache.size >= TOKEN_CACHE_MAX) {
    const oldest = tokenCache.keys().next().value;
    if (oldest === undefined) break;
    tokenCache.delete(oldest);
  }
  const ttl = caller.limit.enforced ? ENFORCED_CACHE_TTL_MS : TOKEN_CACHE_TTL_MS;
  tokenCache.set(key, { caller, expires: now + ttl });
}

// ---- Helpers ----

function relayFor(env: Env, accountId: string) {
  return env.RELAY.get(env.RELAY.idFromName(`u:${accountId}`));
}

function requireUpgrade(request: Request): void {
  if ((request.headers.get('upgrade') ?? '').toLowerCase() !== 'websocket') {
    throw new ApiError(400, 'bad_request', 'Expected a WebSocket upgrade.');
  }
}

/** Carries only the headers the Worker sets itself. Client headers are never copied. */
function internalRequest(path: string, identity: Record<string, string>): Request {
  const headers = new Headers({ upgrade: 'websocket' });
  for (const [name, value] of Object.entries(identity)) headers.set(name, value);
  return new Request(`https://relay.internal${path}`, { headers });
}

async function jsonBody(request: Request): Promise<Record<string, unknown>> {
  const text = await request.text();
  if (text.length > BODY_MAX_CHARS) throw new ApiError(400, 'bad_request', 'The request body is too large.');
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    throw new ApiError(400, 'bad_request', 'The request body must be JSON.');
  }
  if (!isRecord(value)) throw new ApiError(400, 'bad_request', 'The request body must be a JSON object.');
  return value;
}
