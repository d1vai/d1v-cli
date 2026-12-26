// Test helpers: a stand-in backend, a real Worker started with wrangler, and real WebSocket clients.
import { createHash, randomBytes } from 'node:crypto';
import { createServer, type IncomingMessage, type Server } from 'node:http';
import net from 'node:net';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { unstable_startWorker } from 'wrangler';
import WebSocket from 'ws';

export const RUN = randomBytes(3).toString('hex');

/**
 * Any ok-<label> token is a valid user, with account id t<RUN><label>. ok-<label>~<n> is
 * another token of the same account, so the Worker's 60 s cache does not answer for it.
 */
export const user = (label: string) => `ok-${label}`;
export const accountOf = (label: string) => `t${RUN}${label}`;

export function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const port = (srv.address() as net.AddressInfo).port;
      srv.close(() => resolve(port));
    });
  });
}

/**
 * Stand-in backend: only GET /api/user/cloud-computer. It counts how often each token is
 * asked, and `limits` sets the plan part of an account's answer, by label.
 */
export function startBackend(): { server: Server; hits: Map<string, number>; limits: Map<string, object> } {
  const hits = new Map<string, number>();
  const limits = new Map<string, object>();
  const server = createServer((req, res) => {
    const token = (req.headers.authorization ?? '').replace(/^Bearer /, '');
    hits.set(token, (hits.get(token) ?? 0) + 1);
    res.setHeader('content-type', 'application/json');
    if (req.method !== 'GET' || req.url !== '/api/user/cloud-computer') {
      res.statusCode = 404;
      res.end('{}');
    } else if (/^status-\d{3}/.test(token)) {
      const code = Number(token.slice(7, 10));
      res.statusCode = code;
      if (code >= 300 && code < 400) res.setHeader('location', 'http://127.0.0.1:1/elsewhere');
      res.end('{}');
    } else if (token.startsWith('code-')) {
      res.end(JSON.stringify({ code: 7, message: 'no', data: null }));
    } else if (token.startsWith('ok-')) {
      const label = token.slice(3).split('~')[0]!;
      const limit = limits.get(label) ?? { plan: 'free', max_computers: 1, enforced: false };
      res.end(JSON.stringify({ code: 0, message: 'ok', data: { id: accountOf(label), ...limit } }));
    } else {
      res.statusCode = 401;
      res.end(JSON.stringify({ code: 401, message: 'bad token', data: null }));
    }
  });
  return { server, hits, limits };
}

/** Starts a relay Worker with wrangler, binding the given plain-text variables. */
export async function startRelay(
  vars: Record<string, string>,
  entrypoint?: string,
): Promise<{ port: number; stop: () => Promise<void> }> {
  const port = await freePort();
  const handle = await unstable_startWorker({
    config: join(dirname(fileURLToPath(import.meta.url)), '..', 'wrangler.jsonc'),
    ...(entrypoint ? { entrypoint } : {}),
    bindings: Object.fromEntries(Object.entries(vars).map(([k, v]) => [k, { type: 'plain_text' as const, value: v }])),
    dev: { server: { hostname: '127.0.0.1', port }, inspector: false, logLevel: 'none' },
  });
  await handle.ready;
  return { port, stop: () => handle.dispose() };
}

export function listen(server: Server): Promise<number> {
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve((server.address() as net.AddressInfo).port));
  });
}

export interface Host {
  key: Buffer;
  hostId: string;
  publicKey: string;
}

export function makeHost(): Host {
  const key = randomBytes(32);
  return {
    key,
    hostId: createHash('sha256').update(key).digest('hex').slice(0, 32),
    publicKey: key.toString('base64'),
  };
}

export const deviceId = () => randomBytes(16).toString('hex');

export class Refusal extends Error {
  readonly status: number;
  readonly body: Record<string, unknown>;

  constructor(status: number, body: Record<string, unknown>) {
    super(`refused with ${status}`);
    this.status = status;
    this.body = body;
  }
}

export interface Peer {
  ws: WebSocket;
  /** Next text frame (throws on timeout). */
  next(ms?: number): Promise<string>;
  /** Puts a frame back, so next() returns it first. */
  unshift(frame: string): void;
  /** Next frame, parsed as JSON. */
  json(ms?: number): Promise<Record<string, any>>;
  /** Close code and reason, once the socket closes. */
  closed: Promise<{ code: number; reason: string }>;
  /** Close code, waiting up to ms milliseconds. */
  closeCode(ms?: number): Promise<number>;
  /** Asserts that no frame arrives within ms milliseconds. */
  noFrame(ms?: number): Promise<void>;
}

const open = new Set<WebSocket>();

export async function closeAllSockets(): Promise<void> {
  for (const ws of open) ws.terminate();
  open.clear();
}

function withTimeout<T>(p: Promise<T>, ms: number, what: string): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out: ${what}`)), ms);
  });
  return Promise.race([p, timeout]).finally(() => clearTimeout(timer));
}

/**
 * Waits for the server's close code.
 *
 * In the local runtime (wrangler's proxy), a socket closed from another socket's event only
 * finishes its TCP close when the Worker stops, so the 'close' event comes very late. The
 * close frame has already arrived by then, so this reads the code ws recorded (private fields,
 * test-only). The 'close' event is still the fallback.
 */
async function closeCodeOf(ws: WebSocket, closed: Promise<{ code: number }>, ms: number): Promise<number> {
  const internal = ws as unknown as { _closeFrameReceived?: boolean; _closeCode?: number };
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    if (internal._closeFrameReceived && typeof internal._closeCode === 'number') return internal._closeCode;
    const code = await Promise.race([closed.then((c) => c.code), new Promise<undefined>((r) => setTimeout(() => r(undefined), 20))]);
    if (code !== undefined) return code;
  }
  throw new Error('timed out: waiting for close');
}

function peerOf(ws: WebSocket): Peer {
  const queue: string[] = [];
  const waiting: Array<(m: string) => void> = [];
  ws.on('message', (data, isBinary) => {
    const m = isBinary ? '<binary>' : data.toString();
    const w = waiting.shift();
    if (w) w(m);
    else queue.push(m);
  });
  const closed = new Promise<{ code: number; reason: string }>((resolve) => {
    ws.once('close', (code, reason) => resolve({ code, reason: reason.toString() }));
  });
  const next = (ms = 3000): Promise<string> => {
    if (queue.length > 0) return Promise.resolve(queue.shift()!);
    let waiter!: (m: string) => void;
    const frame = new Promise<string>((resolve) => waiting.push((waiter = resolve)));
    // A wait that timed out must not swallow the next frame.
    return withTimeout(frame, ms, 'waiting for a frame').catch((err) => {
      const i = waiting.indexOf(waiter);
      if (i >= 0) waiting.splice(i, 1);
      throw err;
    });
  };
  return {
    ws,
    next,
    unshift: (frame) => void queue.unshift(frame),
    json: async (ms) => JSON.parse(await next(ms)) as Record<string, any>,
    closed,
    closeCode: (ms = 3000) => closeCodeOf(ws, closed, ms),
    noFrame: async (ms = 400) => {
      const m = await next(ms).then(
        (v) => v,
        () => null,
      );
      if (m !== null) throw new Error(`unexpected frame: ${m.slice(0, 120)}`);
    },
  };
}

export function connect(port: number, path: string, headers: Record<string, string> = {}): Promise<Peer> {
  const ws = new WebSocket(`ws://127.0.0.1:${port}${path}`, { headers });
  open.add(ws);
  ws.once('close', () => open.delete(ws));
  return new Promise<Peer>((resolve, reject) => {
    ws.once('open', () => resolve(peerOf(ws)));
    ws.once('unexpected-response', (_req, res) => {
      readBody(res).then(
        (text) => {
          let body: Record<string, unknown> = {};
          try {
            body = JSON.parse(text);
          } catch {
            body = { raw: text };
          }
          reject(new Refusal(res.statusCode ?? 0, body));
        },
        reject,
      );
    });
    ws.once('error', reject);
  });
}

/** Connects a computer and takes the plan frame that follows the device list. */
export async function connectComputer(port: number, token: string): Promise<Peer> {
  const peer = await connect(port, '/v1/host', bearer(token));
  const devices = await peer.next();
  const plan = await peer.json();
  if (plan.t !== 'plan') throw new Error(`expected a plan frame, got ${plan.t}`);
  peer.unshift(devices);
  return peer;
}

/** Expects the connection to be refused. Returns the status code and JSON body. */
export async function refusal(port: number, path: string, headers: Record<string, string> = {}): Promise<Refusal> {
  try {
    const peer = await connect(port, path, headers);
    peer.ws.terminate();
  } catch (err) {
    if (err instanceof Refusal) return err;
    throw err;
  }
  throw new Error(`expected ${path} to be refused`);
}

function readBody(res: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    let text = '';
    res.setEncoding('utf8');
    res.on('data', (c: string) => (text += c));
    res.on('end', () => resolve(text));
    res.on('error', reject);
  });
}

export const bearer = (token: string) => ({ authorization: `Bearer ${token}` });
