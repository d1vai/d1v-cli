# d1v-relay

The relay for Cloud Computer. A user turns their Mac into a cloud computer in the D1V
desktop app, and phones signed in to the same account reach its local sessions through
this Worker (`relay.d1v.ai`). The contract is `../docs/local-daemon/remote-control.md`, section 2.

## What it does

- Checks the user's sign-in token with the D1V backend; positive answers are kept 60 seconds.
- Keeps one Durable Object per account (`AccountRelay`) with its computers, phones and
  token hashes, and passes frames between a phone and its computer.
- Uses the WebSocket Hibernation API, so idle connections cost nothing.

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
