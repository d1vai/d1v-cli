// The real Worker with two test hooks: Analytics Engine writes are recorded, and an account's
// storage can be put back to the schema that was deployed before the plan limit.
import worker, { AccountRelay as Relay, type Env } from '../../src/index.ts';

const points: AnalyticsEngineDataPoint[] = [];

// Accounts ending in "boom" stand for a dataset that fails.
const STATS: AnalyticsEngineDataset = {
  writeDataPoint(point) {
    if (String(point?.indexes?.[0]).endsWith('boom')) throw new Error('no dataset');
    points.push(point!);
  },
};

export type LegacyHost = { host_id: string; public_key: string; token_hash: string; created_at: number };

export class AccountRelay extends Relay {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, { ...env, STATS });
  }

  async seedLegacy(hosts: LegacyHost[]): Promise<void> {
    const sql = this.ctx.storage.sql;
    for (const table of ['hosts', 'plan_limit', 'counted']) sql.exec(`DROP TABLE ${table}`);
    sql.exec(`CREATE TABLE hosts (
      host_id TEXT PRIMARY KEY, name TEXT NOT NULL, platform TEXT NOT NULL, public_key TEXT NOT NULL,
      token_hash TEXT NOT NULL, created_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL)`);
    for (const h of hosts) {
      sql.exec(
        "INSERT INTO hosts VALUES (?, 'Old Mac', 'macos', ?, ?, ?, ?)",
        h.host_id,
        h.public_key,
        h.token_hash,
        h.created_at,
        h.created_at,
      );
    }
    await this.ctx.storage.sync();
  }

  /** The next request builds a new object over the same storage. */
  restart(): void {
    this.ctx.abort('restart');
  }
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === '/test/points') {
      const account = url.searchParams.get('account');
      return Response.json(points.filter((p) => p.indexes?.[0] === account));
    }
    if (url.pathname === '/test/legacy') {
      const id = env.RELAY.idFromName(`u:${url.searchParams.get('account')}`);
      const relay = () => env.RELAY.get(id) as unknown as DurableObjectStub<AccountRelay>;
      await relay().seedLegacy(await request.json<LegacyHost[]>());
      await Promise.resolve(relay().restart()).catch(() => {});
      return new Response('ok');
    }
    return worker.fetch(request, env);
  },
};
