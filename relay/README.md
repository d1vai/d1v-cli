# d1v-relay

The relay for Cloud Computer. A user turns their Mac into a cloud computer in the D1V
desktop app, and phones signed in to the same account reach its local sessions through
this Worker (`relay.d1v.ai`). The contract is `../docs/local-daemon/remote-control.md`, section 2.

## What it does

- Checks the user's sign-in token with the D1V backend (`/api/user/cloud-computer`, which also
  gives the plan's computer limit); positive answers are kept 60 seconds,
  10 while the limit is enforced.
- Keeps one Durable Object per account (`AccountRelay`) with its computers, phones and
  token hashes, the latest plan limit, and passes frames between a phone and its computer.
- Uses the WebSocket Hibernation API, so idle connections cost nothing.

## Plan limit

The D1V plan covers a number of computers per account. When the backend says the limit is
enforced, the computers after that number (registration order, `POST /v1/hosts/{id}/use`
moves one to the front) are paused: phones get 402 `host_paused`, or close 4402 if already
connected. A paused computer stays registered and connected. An upgrade takes up to 10 seconds
to show. When not enforced, the limit is only counted. Details are in the contract.

## Counts

The Analytics Engine dataset `d1v_cloud_computers` gets one data point after a registration or
removal, and otherwise at most one a day per account: `index1` account id; `blob1` plan,
`blob2` `enforced` or `observed`; `double1` computers, `double2` limit, `double3` computers over
the limit. Query it with the SQL API (the API token needs Account Analytics Read):

```sh
curl "https://api.cloudflare.com/client/v4/accounts/$CLOUDFLARE_ACCOUNT_ID/analytics_engine/sql" \
  -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" \
  --data "SELECT blob1 AS plan, blob2 AS mode, count(DISTINCT index1) AS accounts_over_limit
          FROM d1v_cloud_computers
          WHERE double3 > 0 AND timestamp > NOW() - INTERVAL '30' DAY
          GROUP BY plan, mode"
```

## Logs

Every WebSocket message is an invocation, so `wrangler.jsonc` keeps 1% of logs
(`head_sampling_rate: 0.01`) and no invocation logs. While debugging, set both
`head_sampling_rate` values to `1` and `invocation_logs` to `true`, deploy, and revert
afterwards.

## What it can and cannot see

- It sees account ids, computer and phone ids, names, platforms, models and timestamps.
- Session data passes through as ciphertext: never read, never stored.
- Tokens, names and frame contents are never logged.

## Develop, test, deploy

```sh
npm install
npm run dev        # wrangler dev on port 8799
npm run typecheck  # src and tests
npm test           # real Worker, stub backend, real WebSockets (about 10 s)
npm run deploy     # wrangler deploy, with the Cloudflare account that owns d1v.ai
```

A computer that sends no ping for 75 seconds is treated as offline; `HOST_STALE_MS` overrides that in tests.

The tests start the Worker with `unstable_startWorker` against a local backend stub and
leave no process behind. `wrangler.jsonc` holds the `relay.d1v.ai` route, the
`AccountRelay` Durable Object and its migration.
