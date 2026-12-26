// One Durable Object per D1V account: stores the account's computers and phones and
// forwards ciphertext frames between them. Uses the WebSocket Hibernation API, so every
// piece of state lives in SQLite or in socket attachments, never only in memory.
import { DurableObject } from 'cloudflare:workers';
import type { Env } from './index.ts';
import {
  constantTimeEqual,
  errorResponse,
  isHex32,
  isRecord,
  parseHostToken,
  sha256Hex,
  type Caller,
  type DeviceInput,
  type Limit,
} from './validate.ts';

const MAX_HOSTS = 16;
const MAX_DEVICES = 32;
const MAX_PHONES_PER_HOST = 16;
const MAX_MESSAGE_BYTES = 128 * 1024;
const MAX_NEW_CONNECTIONS_PER_MINUTE = 60;

/**
 * A computer whose socket has shown no sign of life for this long is treated as gone.
 * The computer sends a ping every 25 seconds, so 75 seconds is three missed pings.
 * Tests lower it with the HOST_STALE_MS variable.
 */
export const DEFAULT_HOST_STALE_MS = 75_000;

const SCHEMA = [
  `CREATE TABLE IF NOT EXISTS hosts (
     host_id TEXT PRIMARY KEY,
     name TEXT NOT NULL,
     platform TEXT NOT NULL,
     public_key TEXT NOT NULL,
     token_hash TEXT NOT NULL,
     created_at INTEGER NOT NULL,
     last_seen_at INTEGER NOT NULL,
     position INTEGER NOT NULL DEFAULT 0
   )`,
  `CREATE TABLE IF NOT EXISTS devices (
     device_id TEXT PRIMARY KEY,
     name TEXT NOT NULL,
     platform TEXT NOT NULL,
     model TEXT NOT NULL,
     last_seen_at INTEGER NOT NULL
   )`,
  // One row each: the latest limit seen, and the UTC day the computers were last counted.
  `CREATE TABLE IF NOT EXISTS plan_limit (
     id INTEGER PRIMARY KEY CHECK (id = 1),
     plan TEXT NOT NULL,
     max_computers INTEGER NOT NULL,
     enforced INTEGER NOT NULL
   )`,
  `CREATE TABLE IF NOT EXISTS counted (id INTEGER PRIMARY KEY CHECK (id = 1), day INTEGER NOT NULL)`,
];

/** Socket attachments: identity that must survive hibernation. */
type HostAtt = {
  role: 'host';
  host_id: string;
  /** Random id of this computer connection; phones remember the link they were opened on. */
  link: string;
  connected_at: number;
  /** Set once the connection is replaced, dropped or found stale. */
  retired?: boolean;
  /** The last plan frame sent, so an unchanged one is not repeated. */
  plan?: string;
};
type ClientAtt = { role: 'client'; conn: string; host_id: string; device_id: string; link: string; quiet?: boolean };
type Att = HostAtt | ClientAtt;

export type Failure = { ok: false; status: number; code: string; message: string };
export type Outcome = { ok: true } | Failure;

type HostRow = { host_id: string; name: string; platform: string; public_key: string; last_seen_at: number };
type DeviceRow = { device_id: string; name: string; platform: string; model: string; last_seen_at: number };

const fail = (status: number, code: string, message: string): Failure => ({ ok: false, status, code, message });

function attOf(ws: WebSocket): Att | null {
  const a = ws.deserializeAttachment() as Att | null | undefined;
  return a && (a.role === 'host' || a.role === 'client') ? a : null;
}

/** Closes a socket, ignoring the error thrown when it is already closed. */
function closeQuietly(ws: WebSocket, code: number, reason: string): void {
  try {
    ws.close(code, reason);
  } catch {
    // already closed
  }
}

function sendQuietly(ws: WebSocket, text: string): void {
  try {
    ws.send(text);
  } catch {
    // already closed
  }
}

function staleAfterMs(raw: string | undefined): number {
  const n = Number(raw);
  return raw !== undefined && Number.isFinite(n) && n > 0 ? n : DEFAULT_HOST_STALE_MS;
}

export class AccountRelay extends DurableObject<Env> {
  private readonly db: SqlStorage;
  private readonly staleMs: number;
  // In-memory rate-limit counter. Losing it on eviction is acceptable.
  private connTimes: number[] = [];

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.db = ctx.storage.sql;
    this.staleMs = staleAfterMs(env.HOST_STALE_MS);
    ctx.blockConcurrencyWhile(async () => {
      for (const stmt of SCHEMA) this.db.exec(stmt);
      this.migrate();
    });
    // Pings are answered by the runtime, so they never wake the object.
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair('ping', 'pong'));
  }

  // ---- Methods called by the Worker (the Worker has already verified the account) ----

  async registerHost(caller: Caller, input: {
    hostId: string;
    name: string;
    platform: string;
    publicKey: string;
    tokenHash: string;
  }): Promise<Outcome> {
    this.saveLimit(caller.limit);
    const existing = this.one<{ host_id: string }>('SELECT host_id FROM hosts WHERE host_id = ?', input.hostId);
    const now = Date.now();
    if (existing) {
      this.db.exec(
        'UPDATE hosts SET name = ?, platform = ?, public_key = ?, token_hash = ? WHERE host_id = ?',
        input.name,
        input.platform,
        input.publicKey,
        input.tokenHash,
        input.hostId,
      );
      // The old token is void: its computer connection and phones go too.
      this.dropHost(input.hostId, 4403, 'token_replaced');
    } else {
      if (this.count('hosts') >= MAX_HOSTS) {
        this.settle(caller.accountId);
        return fail(429, 'too_many', `This account already has ${MAX_HOSTS} computers.`);
      }
      this.db.exec(
        `INSERT INTO hosts (host_id, name, platform, public_key, token_hash, created_at, last_seen_at, position)
         VALUES (?, ?, ?, ?, ?, ?, ?, (SELECT COALESCE(MAX(position), 0) + 1 FROM hosts))`,
        input.hostId,
        input.name,
        input.platform,
        input.publicKey,
        input.tokenHash,
        now,
        now,
      );
    }
    this.settle(caller.accountId, true);
    return { ok: true };
  }

  async listHosts(caller: Caller): Promise<{ hosts: Array<HostRow & { online: boolean; paused: boolean }>; limit: Limit }> {
    this.saveLimit(caller.limit);
    this.settle(caller.accountId);
    const paused = this.pausedHosts(caller.limit);
    const hosts = this.orderedHosts().map((row) => {
      const online = this.hostSocket(row.host_id) !== undefined;
      return { ...row, online, last_seen_at: online ? Date.now() : row.last_seen_at, paused: paused.has(row.host_id) };
    });
    return { hosts, limit: caller.limit };
  }

  /** Puts a computer before all others, so it is one of those the plan covers. */
  async useHost(caller: Caller, hostId: string): Promise<Outcome> {
    this.saveLimit(caller.limit);
    const known = this.one<{ host_id: string }>('SELECT host_id FROM hosts WHERE host_id = ?', hostId);
    if (known) {
      this.db.exec('UPDATE hosts SET position = (SELECT MIN(position) - 1 FROM hosts) WHERE host_id = ?', hostId);
    }
    this.settle(caller.accountId);
    return known ? { ok: true } : fail(404, 'unknown_host', 'This computer is not registered to your account.');
  }

  /**
   * auth is the caller when the Worker has verified a user token. Otherwise it is the
   * computer's own token, checked here against the stored SHA-256 in constant time.
   */
  async deleteHost(hostId: string, auth: Caller | { hostToken: string }): Promise<Outcome> {
    const caller = 'limit' in auth ? auth : null;
    if (caller) this.saveLimit(caller.limit);
    const row = this.one<{ token_hash: string }>('SELECT token_hash FROM hosts WHERE host_id = ?', hostId);
    if (!row) {
      if (caller) this.settle(caller.accountId);
      return fail(404, 'unknown_host', 'This computer is not registered to your account.');
    }
    let accountId = caller?.accountId;
    if ('hostToken' in auth) {
      const parsed = parseHostToken(auth.hostToken);
      if (!parsed || parsed.hostId !== hostId) return fail(401, 'unauthorized', 'The host token is not valid.');
      if (!constantTimeEqual(await sha256Hex(auth.hostToken), row.token_hash)) {
        return fail(401, 'unauthorized', 'The host token is not valid.');
      }
      accountId = parsed.accountId;
    }
    this.dropHost(hostId, 4403, 'host_removed');
    this.db.exec('DELETE FROM hosts WHERE host_id = ?', hostId);
    this.settle(accountId!, true);
    return { ok: true };
  }

  async putDevice(caller: Caller, deviceId: string, input: DeviceInput): Promise<Outcome> {
    this.saveLimit(caller.limit);
    this.settle(caller.accountId);
    const known = this.one<{ device_id: string }>('SELECT device_id FROM devices WHERE device_id = ?', deviceId);
    if (!known && this.count('devices') >= MAX_DEVICES) {
      return fail(429, 'too_many', `This account already has ${MAX_DEVICES} devices.`);
    }
    this.db.exec(
      `INSERT INTO devices (device_id, name, platform, model, last_seen_at) VALUES (?, ?, ?, ?, ?)
       ON CONFLICT(device_id) DO UPDATE SET name = excluded.name, platform = excluded.platform,
         model = excluded.model, last_seen_at = excluded.last_seen_at`,
      deviceId,
      input.name,
      input.platform,
      input.model,
      Date.now(),
    );
    this.pushDevices();
    return { ok: true };
  }

  async deleteDevice(caller: Caller, deviceId: string): Promise<Outcome> {
    this.saveLimit(caller.limit);
    this.settle(caller.accountId);
    this.db.exec('DELETE FROM devices WHERE device_id = ?', deviceId);
    for (const ws of this.ctx.getWebSockets()) {
      const a = attOf(ws);
      if (a?.role === 'client' && a.device_id === deviceId) closeQuietly(ws, 4403, 'signed_out');
    }
    this.pushDevices();
    return { ok: true };
  }

  // ---- WebSocket upgrades (called only by the Worker, which sets the identity headers) ----

  override async fetch(request: Request): Promise<Response> {
    if ((request.headers.get('upgrade') ?? '').toLowerCase() !== 'websocket') {
      return errorResponse(400, 'bad_request', 'Expected a WebSocket upgrade.');
    }
    const path = new URL(request.url).pathname;
    if (path === '/internal/host') return this.acceptHost(request);
    if (path === '/internal/client') return this.acceptClient(request);
    return errorResponse(404, 'not_found', 'Not found.');
  }

  private async acceptHost(request: Request): Promise<Response> {
    const hostId = request.headers.get('x-relay-host-id') ?? '';
    const token = request.headers.get('x-relay-host-token') ?? '';
    const parsed = parseHostToken(token);
    if (!parsed || parsed.hostId !== hostId) {
      return errorResponse(401, 'unauthorized', 'The host token is not valid.');
    }
    const row = this.one<{ token_hash: string }>('SELECT token_hash FROM hosts WHERE host_id = ?', hostId);
    if (!row || !constantTimeEqual(await sha256Hex(token), row.token_hash)) {
      return errorResponse(401, 'unauthorized', 'The host token is not valid. Register this computer again.');
    }
    if (!this.takeConnectionSlot()) {
      return errorResponse(429, 'too_many', 'Too many connections in a minute. Wait a moment and retry.');
    }
    // A new computer connection replaces the old one: old connection 4409, its phones 4410.
    this.dropHost(hostId, 4409, 'replaced');

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    const att: HostAtt = { role: 'host', host_id: hostId, link: crypto.randomUUID(), connected_at: Date.now() };
    this.ctx.acceptWebSocket(server, [`host:${hostId}`]);
    server.serializeAttachment(att);
    this.db.exec('UPDATE hosts SET last_seen_at = ? WHERE host_id = ?', Date.now(), hostId);
    this.pushDevices(server);
    this.applyPlan();
    return new Response(null, { status: 101, webSocket: client });
  }

  private acceptClient(request: Request): Response {
    const hostId = request.headers.get('x-relay-host-id') ?? '';
    const deviceId = request.headers.get('x-relay-device-id') ?? '';
    if (!isHex32(hostId) || !isHex32(deviceId)) {
      return errorResponse(400, 'bad_request', 'host_id and device_id must be 32 lowercase hex characters.');
    }
    // Set by the Worker from the checked user token.
    const caller = JSON.parse(request.headers.get('x-relay-caller') ?? '') as Caller;
    this.saveLimit(caller.limit);
    this.settle(caller.accountId);
    if (!this.takeConnectionSlot()) {
      return errorResponse(429, 'too_many', 'Too many connections in a minute. Wait a moment and retry.');
    }
    const known = this.one<{ host_id: string }>('SELECT host_id FROM hosts WHERE host_id = ?', hostId);
    if (!known) return errorResponse(404, 'unknown_host', 'This computer is not registered to your account.');
    if (this.pausedHosts(caller.limit).has(hostId)) {
      return errorResponse(402, 'host_paused', "Your D1V plan's computer limit has paused this computer.");
    }
    const host = this.hostSocket(hostId);
    if (!host) return errorResponse(503, 'host_offline', 'This computer is offline.');
    if (this.phoneSockets(hostId).length >= MAX_PHONES_PER_HOST) {
      return errorResponse(429, 'too_many', `This computer already has ${MAX_PHONES_PER_HOST} phones connected.`);
    }

    const conn = crypto.randomUUID();
    const hostAtt = attOf(host) as HostAtt;
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server, [`host:${hostId}`, `client:${conn}`]);
    const att: ClientAtt = { role: 'client', conn, host_id: hostId, device_id: deviceId, link: hostAtt.link };
    server.serializeAttachment(att);
    sendQuietly(host, JSON.stringify({ t: 'open', c: conn, device_id: deviceId }));
    return new Response(null, { status: 101, webSocket: client });
  }

  // ---- Messages and closes after hibernation ----

  override async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const a = attOf(ws);
    if (!a) {
      closeQuietly(ws, 1011, 'no_state');
      return;
    }
    const size = typeof message === 'string' ? new TextEncoder().encode(message).byteLength : message.byteLength;
    if (size > MAX_MESSAGE_BYTES) {
      closeQuietly(ws, 1009, 'message_too_large');
      return;
    }
    if (a.role === 'client') this.fromPhone(ws, a, message);
    else this.fromHost(ws, a, message);
  }

  override async webSocketClose(ws: WebSocket, _code: number, _reason: string, _wasClean: boolean): Promise<void> {
    this.handleGone(ws);
    closeQuietly(ws, 1000, '');
  }

  override async webSocketError(ws: WebSocket, _error: unknown): Promise<void> {
    this.handleGone(ws);
    closeQuietly(ws, 1011, 'socket_error');
  }

  private fromPhone(ws: WebSocket, a: ClientAtt, message: string | ArrayBuffer): void {
    // Already closed from this side: nothing more goes to the computer.
    if (a.quiet) return;
    if (typeof message !== 'string') {
      closeQuietly(ws, 1003, 'text_only');
      return;
    }
    const host = this.hostSocket(a.host_id);
    if (!host || (attOf(host) as HostAtt).link !== a.link) {
      closeQuietly(ws, 4410, 'computer_offline');
      return;
    }
    // The phone's text frame goes to the computer unchanged, as the value of d.
    sendQuietly(host, JSON.stringify({ t: 'msg', c: a.conn, d: message }));
  }

  private fromHost(ws: WebSocket, a: HostAtt, message: string | ArrayBuffer): void {
    if (typeof message !== 'string') {
      closeQuietly(ws, 1008, 'bad_frame');
      return;
    }
    let frame: unknown;
    try {
      frame = JSON.parse(message);
    } catch {
      closeQuietly(ws, 1008, 'bad_frame');
      return;
    }
    if (!isRecord(frame) || typeof frame.c !== 'string' || frame.c.length === 0 || frame.c.length > 64) {
      closeQuietly(ws, 1008, 'bad_frame');
      return;
    }
    // A computer may only write to phones attached to itself. Unknown connections are ignored.
    const phone = this.phoneSocket(a, frame.c);
    if (frame.t === 'msg') {
      if (typeof frame.d !== 'string') {
        closeQuietly(ws, 1008, 'bad_frame');
        return;
      }
      if (phone) sendQuietly(phone, frame.d);
    } else if (frame.t === 'close') {
      if (phone) {
        // The computer closed this phone itself, so do not report the close back to it.
        phone.serializeAttachment({ ...(attOf(phone) as ClientAtt), quiet: true });
        closeQuietly(phone, 4403, 'closed_by_computer');
      }
    } else {
      closeQuietly(ws, 1008, 'bad_frame');
    }
  }

  private handleGone(ws: WebSocket): void {
    const a = attOf(ws);
    if (!a) return;
    if (a.role === 'host') {
      if (!a.retired) this.db.exec('UPDATE hosts SET last_seen_at = ? WHERE host_id = ?', Date.now(), a.host_id);
      // Phones are dropped only when no other live computer connection remains.
      // A replacement is still connected at this point, so nothing happens then.
      if (!this.hostSocket(a.host_id, ws)) this.dropPhones(a.host_id, 'computer_offline');
      return;
    }
    if (a.quiet) return;
    const host = this.hostSocket(a.host_id);
    if (host && (attOf(host) as HostAtt).link === a.link) {
      sendQuietly(host, JSON.stringify({ t: 'close', c: a.conn }));
    }
  }

  // ---- Plan limit ----

  /** Adds the order column to a hosts table made before the plan limit: registration order. */
  private migrate(): void {
    const columns = this.db.exec<{ name: string }>('PRAGMA table_info(hosts)').toArray();
    if (columns.some((c) => c.name === 'position')) return;
    this.db.exec('ALTER TABLE hosts ADD COLUMN position INTEGER NOT NULL DEFAULT 0');
    this.db.exec('UPDATE hosts SET position = created_at');
  }

  private limit(): Limit | undefined {
    const row = this.one<{ plan: string; max_computers: number; enforced: number }>(
      'SELECT plan, max_computers, enforced FROM plan_limit',
    );
    return row && { ...row, enforced: row.enforced === 1 };
  }

  /** Stores the latest limit, writing only when it changed. Follow with settle(). */
  private saveLimit(next: Limit): void {
    const old = this.limit();
    if (old?.plan === next.plan && old.max_computers === next.max_computers && old.enforced === next.enforced) return;
    this.db.exec(
      'INSERT OR REPLACE INTO plan_limit (id, plan, max_computers, enforced) VALUES (1, ?, ?, ?)',
      next.plan,
      next.max_computers,
      next.enforced ? 1 : 0,
    );
  }

  private orderedHosts(): HostRow[] {
    return this.db
      .exec<HostRow>('SELECT host_id, name, platform, public_key, last_seen_at FROM hosts ORDER BY position, created_at')
      .toArray();
  }

  /** Computed from the order and the limit, never stored. */
  private pausedHosts(limit: Limit): Set<string> {
    if (!limit.enforced) return new Set();
    return new Set(this.orderedHosts().slice(limit.max_computers).map((h) => h.host_id));
  }

  /** Runs after a request has made its changes: tells the computers, then counts. */
  private settle(accountId: string, changed = false): void {
    this.applyPlan();
    this.record(accountId, changed);
  }

  /** Sends each computer its plan frame if it differs from the last one, and closes the phones of paused ones. */
  private applyPlan(): void {
    const limit = this.limit();
    const sockets = this.ctx.getWebSockets();
    if (!limit || sockets.length === 0) return;
    const paused = this.pausedHosts(limit);
    for (const ws of sockets) {
      const a = attOf(ws);
      if (a?.role !== 'host' || a.retired) continue;
      const frame = JSON.stringify({
        t: 'plan',
        paused: paused.has(a.host_id),
        plan: limit.plan,
        max_computers: limit.max_computers,
      });
      if (a.plan === frame) continue;
      ws.serializeAttachment({ ...a, plan: frame });
      sendQuietly(ws, frame);
    }
    for (const ws of sockets) {
      const a = attOf(ws);
      if (a?.role !== 'client' || a.quiet || !paused.has(a.host_id)) continue;
      // Tell the computer now rather than when the phone answers the close.
      const host = this.hostSocket(a.host_id);
      if (host && (attOf(host) as HostAtt).link === a.link) sendQuietly(host, JSON.stringify({ t: 'close', c: a.conn }));
      ws.serializeAttachment({ ...a, quiet: true });
      closeQuietly(ws, 4402, 'host_paused');
    }
  }

  /** One data point after a registration or removal (changed), otherwise at most one a UTC day. */
  private record(accountId: string, changed: boolean): void {
    const limit = this.limit();
    if (!limit) return;
    const day = Math.floor(Date.now() / 86_400_000);
    if (!changed && this.one<{ day: number }>('SELECT day FROM counted')?.day === day) return;
    this.db.exec('INSERT OR REPLACE INTO counted (id, day) VALUES (1, ?)', day);
    const computers = this.count('hosts');
    try {
      this.env.STATS?.writeDataPoint({
        indexes: [accountId],
        blobs: [limit.plan, limit.enforced ? 'enforced' : 'observed'],
        doubles: [computers, limit.max_computers, Math.max(0, computers - limit.max_computers)],
      });
    } catch {
      // Counting never affects the request
    }
  }

  // ---- Helpers ----

  /**
   * The live computer connection for a host, or undefined. Retired connections are skipped.
   * A connection with no recent ping is retired here: its phones get 4410 and the computer
   * is reported offline with its last ping time.
   */
  private hostSocket(hostId: string, except?: WebSocket): WebSocket | undefined {
    let live: WebSocket | undefined;
    for (const ws of this.ctx.getWebSockets(`host:${hostId}`)) {
      if (ws === except) continue;
      const a = attOf(ws);
      if (a?.role !== 'host' || a.retired) continue;
      if (this.isStale(ws, a)) {
        this.retireStale(ws, a);
        continue;
      }
      live ??= ws;
    }
    return live;
  }

  private lastSeen(ws: WebSocket, a: HostAtt): number {
    return this.ctx.getWebSocketAutoResponseTimestamp(ws)?.getTime() ?? a.connected_at;
  }

  private isStale(ws: WebSocket, a: HostAtt): boolean {
    return Date.now() - this.lastSeen(ws, a) > this.staleMs;
  }

  private retireStale(ws: WebSocket, a: HostAtt): void {
    this.db.exec('UPDATE hosts SET last_seen_at = ? WHERE host_id = ?', this.lastSeen(ws, a), a.host_id);
    ws.serializeAttachment({ ...a, retired: true });
    closeQuietly(ws, 1001, 'stale');
    for (const phone of this.phoneSockets(a.host_id)) {
      const pa = attOf(phone);
      if (pa?.role === 'client' && pa.link === a.link) closeQuietly(phone, 4410, 'computer_offline');
    }
  }

  private phoneSockets(hostId: string): WebSocket[] {
    return this.ctx.getWebSockets(`host:${hostId}`).filter((ws) => attOf(ws)?.role === 'client');
  }

  private phoneSocket(host: HostAtt, conn: string): WebSocket | undefined {
    for (const ws of this.ctx.getWebSockets(`client:${conn}`)) {
      const a = attOf(ws);
      if (a?.role === 'client' && a.host_id === host.host_id && a.link === host.link) return ws;
    }
    return undefined;
  }

  /** Closes the computer's connections (with hostCode) and its phones (4410), retiring them. */
  private dropHost(hostId: string, hostCode: number, reason: string): void {
    for (const ws of this.ctx.getWebSockets(`host:${hostId}`)) {
      const a = attOf(ws);
      if (!a) continue;
      if (a.role === 'host') {
        ws.serializeAttachment({ ...a, retired: true });
        closeQuietly(ws, hostCode, reason);
      } else {
        closeQuietly(ws, 4410, 'computer_offline');
      }
    }
  }

  private dropPhones(hostId: string, reason: string): void {
    for (const ws of this.phoneSockets(hostId)) closeQuietly(ws, 4410, reason);
  }

  /** At most 60 new connections per account per minute (sliding window, kept in memory). */
  private takeConnectionSlot(): boolean {
    const now = Date.now();
    this.connTimes = this.connTimes.filter((t) => now - t < 60_000);
    if (this.connTimes.length >= MAX_NEW_CONNECTIONS_PER_MINUTE) return false;
    this.connTimes.push(now);
    return true;
  }

  /** Sends the account's device list to one computer, or to every live computer. */
  private pushDevices(only?: WebSocket): void {
    const devices = this.db
      .exec<DeviceRow>('SELECT device_id, name, platform, model, last_seen_at FROM devices ORDER BY last_seen_at DESC')
      .toArray();
    const text = JSON.stringify({ t: 'devices', devices });
    const targets = only
      ? [only]
      : this.ctx.getWebSockets().filter((ws) => {
          const a = attOf(ws);
          return a?.role === 'host' && !a.retired;
        });
    for (const ws of targets) sendQuietly(ws, text);
  }

  private count(table: 'hosts' | 'devices'): number {
    return this.one<{ n: number }>(`SELECT COUNT(*) AS n FROM ${table}`)?.n ?? 0;
  }

  private one<T extends Record<string, SqlStorageValue>>(sql: string, ...binds: SqlStorageValue[]): T | undefined {
    return this.db.exec<T>(sql, ...binds).toArray()[0];
  }
}
