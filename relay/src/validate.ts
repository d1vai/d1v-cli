// Input checks and shared helpers. Never logs tokens, names or frame contents.

export const HEX32 = /^[0-9a-f]{32}$/;
const PLATFORM = /^[a-z][a-z0-9_-]{0,31}$/;
const ACCOUNT_ID = /^[A-Za-z0-9-]{1,64}$/;
const HOST_TOKEN = /^hst_([A-Za-z0-9-]{1,64})_([0-9a-f]{32})_([A-Za-z0-9_-]{43})$/;
const NAME_MAX = 80;
const PLAN = /^[a-z0-9_-]{1,32}$/;

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

export function errorResponse(status: number, code: string, message: string): Response {
  return jsonResponse({ error: code, message }, status);
}

export function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json', 'cache-control': 'no-store' },
  });
}

export function isAccountId(value: string): boolean {
  return ACCOUNT_ID.test(value);
}

/** How many computers the account's D1V plan covers; `enforced` false means it is only counted. */
export type Limit = { plan: string; max_computers: number; enforced: boolean };
/** A checked user token: the account and its current limit. */
export type Caller = { accountId: string; limit: Limit };

/** The plan part of the backend's answer, or null when it is malformed. */
export function parseLimit(data: Record<string, unknown>): Limit | null {
  const { plan, max_computers, enforced } = data;
  if (typeof plan !== 'string' || !PLAN.test(plan)) return null;
  if (typeof max_computers !== 'number' || !Number.isInteger(max_computers) || max_computers < 1) return null;
  if (typeof enforced !== 'boolean') return null;
  return { plan, max_computers, enforced };
}

export function isHex32(value: unknown): value is string {
  return typeof value === 'string' && HEX32.test(value);
}

export async function sha256Hex(input: string | Uint8Array): Promise<string> {
  const bytes = typeof input === 'string' ? new TextEncoder().encode(input) : input;
  const digest = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
  return hex(digest);
}

export function hex(bytes: Uint8Array): string {
  let out = '';
  for (const b of bytes) out += b.toString(16).padStart(2, '0');
  return out;
}

/** Decodes standard base64 with padding. Must be exactly 32 bytes in canonical form. */
export function decodePublicKey(value: unknown): Uint8Array | null {
  if (typeof value !== 'string' || value.length !== 44 || !/^[A-Za-z0-9+/]{43}=$/.test(value)) return null;
  let raw: string;
  try {
    raw = atob(value);
  } catch {
    return null;
  }
  if (raw.length !== 32) return null;
  const bytes = Uint8Array.from(raw, (c) => c.charCodeAt(0));
  return btoa(raw) === value ? bytes : null;
}

/** host_id must be the first 32 hex characters of the SHA-256 of the public key. */
export async function hostIdForKey(keyBytes: Uint8Array): Promise<string> {
  return (await sha256Hex(keyBytes)).slice(0, 32);
}

/** Removes control characters and trims, then cuts to 80 characters (not bytes). */
export function cleanName(value: unknown): string | null {
  if (typeof value !== 'string') return null;
  const stripped = value.replace(/\p{Cc}/gu, '').trim();
  return Array.from(stripped).slice(0, NAME_MAX).join('');
}

export function cleanPlatform(value: unknown): string | null {
  return typeof value === 'string' && PLATFORM.test(value) ? value : null;
}

/** Constant-time comparison. Different lengths return false at once; the length is not secret. */
export function constantTimeEqual(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

export function parseHostToken(token: string): { accountId: string; hostId: string } | null {
  const m = HOST_TOKEN.exec(token);
  return m ? { accountId: m[1]!, hostId: m[2]! } : null;
}

/** Makes hst_<account>_<host>_<43 base64url chars>, with a 32-byte random secret. */
export function newHostToken(accountId: string, hostId: string): string {
  const secret = crypto.getRandomValues(new Uint8Array(32));
  const b64 = btoa(String.fromCharCode(...secret));
  return `hst_${accountId}_${hostId}_${b64.replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}`;
}

export interface HostInput {
  hostId: string;
  name: string;
  platform: string;
  publicKey: string;
}

/** Checks the body of POST /v1/hosts. */
export async function checkHostBody(body: Record<string, unknown>): Promise<HostInput> {
  const hostId = body.host_id;
  if (!isHex32(hostId)) throw new ApiError(400, 'bad_request', 'host_id must be 32 lowercase hex characters.');
  const name = cleanName(body.name);
  if (!name) throw new ApiError(400, 'bad_request', 'name is required.');
  const platform = cleanPlatform(body.platform);
  if (!platform) throw new ApiError(400, 'bad_request', 'platform is not valid.');
  const keyBytes = decodePublicKey(body.public_key);
  if (!keyBytes) throw new ApiError(400, 'bad_request', 'public_key must be base64 of exactly 32 bytes.');
  if ((await hostIdForKey(keyBytes)) !== hostId) {
    throw new ApiError(400, 'bad_request', 'host_id does not match public_key.');
  }
  return { hostId, name, platform, publicKey: body.public_key as string };
}

export interface DeviceInput {
  name: string;
  platform: string;
  model: string;
}

/** Checks the body of PUT /v1/devices/{id}. */
export function checkDeviceBody(body: Record<string, unknown>): DeviceInput {
  const name = cleanName(body.name);
  if (!name) throw new ApiError(400, 'bad_request', 'name is required.');
  const platform = cleanPlatform(body.platform);
  if (!platform) throw new ApiError(400, 'bad_request', 'platform is not valid.');
  const model = cleanName(body.model ?? '');
  if (model === null) throw new ApiError(400, 'bad_request', 'model must be a string.');
  return { name, platform, model };
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
