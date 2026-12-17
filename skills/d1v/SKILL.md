---
name: d1v
description: Operate d1v.ai projects and container workspaces with the d1v CLI. Use when a task involves D1V authentication, project binding, workspace synchronization, container commands, environment metadata, preview deployments, deployment status, or a user-confirmed production release.
---

# d1v CLI

Use the installed `d1v` command. For automation and structured inspection, use
`--format json`; never mix JSON output with an interactive shell.

## Safety

- Never print, log, commit, or add API keys, tokens, environment values, or shell tickets to source files, command output, or repository configuration.
- Inspect authentication and project state before changing anything. Check the command exit code and query resulting state; a submitted request is not proof of success.
- Run `pull --dry-run` or `push --dry-run` before changing a local workspace, then inspect repository instructions and local changes.
- Treat preview and production as separate environments. A production release requires an interactive TTY and explicit user confirmation; do not attempt or imply a non-interactive production release.
- If a deployment fails or times out, preserve its deployment/release ID and use `deploy status` or `deploy history` rather than blindly retrying.

## Authenticate and discover

```bash
d1v auth status --format json
d1v project list --format json
d1v github status --format json
```

If authentication is missing, ask the user to run `d1v auth login`. Do not ask
them to paste a token into chat or a command line. An API key supplied through a
secure standard-input workflow can be used with `d1v auth login --api-key`.

## Plan and usage

```bash
d1v user plan --format json
```

Shows the plan (free / build / launch), project count against the cap, and
cloud workspace hours used this month. API error 40301 means the project cap
is reached; 40302 means the monthly cloud workspace hours are used up — local
development, `d1v push` and `d1v deploy` still work. Do not retry these errors;
report them and point the user to upgrading.

## Create a new app

```bash
d1v create <app_name>                          # template: remix-neon-auth-pay
d1v create <app_name> --template <template>    # see `d1v project templates`
```

Creates a cloud development environment (no cloud container is started),
clones the template into `./<app_name>`, binds it, and writes `.env`. Requires
git. Use `--no-database`, `--no-pay`, `--no-pai`, `--no-storage`, `--no-email`
to skip integrations.

To add d1v to a directory that already has code, create only the project and
its environment, then bind it:

```bash
d1v project create --name <app_name> --format json   # project id; no cloud workspace
d1v init . --project-id <project_id>                 # writes .env
```

Neither path starts the cloud workspace, so both work while it is archived.
`d1v project create --cloud-workspace --description "..."` sets the project up
inside the cloud workspace instead; it fails with 409 if the workspace is not
running. Do not start the workspace to get past that unless the user asked
for a cloud-workspace project: drop `--cloud-workspace`.

## Bind a local workspace

```bash
d1v project get <project_id> --format json
d1v init . --project-id <project_id>
d1v pull --dry-run --format json
d1v pull
d1v push --dry-run --format json
d1v push
```

`d1v init` writes local workspace metadata. Do not use `--force` unless the
user explicitly approves replacing an existing binding.

## Run commands in a workspace

Use an interactive shell only when a person needs a terminal:

```bash
d1v shell
d1v shell <project_id>
d1v shell --organization-id <organization_id>
```

- With no target, `d1v shell` opens the personal workspace root.
- A project ID opens that project's directory. Do not combine it with `--organization-id`.
- Interactive shells require a TTY and text output. Do not use `--format json` with `d1v shell`.

For automation, Agent actions, CI, or captured exit status, use `d1v exec` and
place the remote argv after `--`:

```bash
d1v exec -- git status --short
d1v exec --project-id <project_id> -- npm test
d1v exec --organization-id <organization_id> -- pwd
d1v --format json exec --project-id <project_id> -- sh -c 'printf ok; printf problem >&2; exit 7'
```

Read `stdout`, `stderr`, `cwd`, and `exit_code`; a non-zero remote exit is a
failed action. Do not wrap commands in `sh -c` unless shell syntax is required.
Shell access uses a short-lived, single-use ticket. Never print, persist,
forward, or reconstruct terminal WebSocket URLs from that ticket.

## Environment metadata

```bash
d1v env list --project <project_id> --format json
d1v env set --project <project_id> KEY=VALUE --sensitive
```

`d1v create` and `d1v init` write these into `.env`, each with a `#` comment
describing it. Server-side only; never expose keys to the browser. Full
reference: https://www.d1v.ai/docs/environment

| Variables | Service | How to use |
|---|---|---|
| `DATABASE_URL`, `PG*`, `NEON_*` | Neon Postgres | Any Postgres client / Drizzle. |
| `D1V_PAI_BASE_URL` (ends in `/v1`), `D1V_PAI_API_KEY` | PAI model gateway | OpenAI SDK `baseURL`, or Anthropic SDK with the base URL minus `/v1`. List models: `GET $D1V_PAI_BASE_URL/models`. |
| `PAY_BASE_URL` (ends in `/api`), `PAY_API_BASE_URL` (root), `PAY_API_TOKEN` | d1v Pay checkout | Call `$PAY_BASE_URL/...` with `Authorization: Bearer $PAY_API_TOKEN`. Spec: https://pay.d1v.ai/api/openapi.json. `PAY_API_TOKEN` is live (`hub_live_…`, real charges); dev and preview also get `PAY_TEST_API_TOKEN` (`hub_test_…`, Stripe test cards, no charges) for test checkouts. |
| `STORAGE_BASE_URL`, `STORAGE_API_KEY`, `STORAGE_PUBLIC_BASE_URL` | d1v storage | Templates ship `uploadFile()` in `app/services/storage.server.ts`. Guide: https://storage.d1v.ai/docs/upload.md |
| `RESEND_API_KEY`, `RESEND_FROM_EMAIL` | Email | Resend SDK. |
| `D1V_OAUTH_ISSUER`, `D1V_OAUTH_CLIENT_ID`, `D1V_OAUTH_CLIENT_SECRET`, `D1V_OAUTH_APP_ORIGINS` | "Sign in with d1v" | OAuth/OIDC client; templates already wire it. |
| `D1V_JOBS_API_URL` (ends in `/v1`), `D1V_JOBS_TOKEN`, `D1V_CRON_SECRET` | d1v Jobs | Delayed callbacks and crons; see "Scheduled callbacks" below. |

Turn on a missing service for an existing project (idempotent):

```bash
d1v project ensure database pay pai storage email d1v-login jobs --project-id <project_id> --format json
d1v pull   # or: d1v init . --project-id <project_id> to refresh .env
```

`d1v create` enables database, pay, PAI, storage and email by default
(`--no-*` to skip). `d1v init` on an existing project only enables pay and
database when asked (`--pay`, `--database`), because it must not add billing
or a database to a project that did not have one.

The default list output keeps sensitive values redacted. Do not use `--reveal`,
`env get --reveal`, or `env export` unless the user explicitly asks for the
secret material and has provided a safe destination outside version control.

## Scheduled callbacks (d1v Jobs)

d1v Jobs (`https://jobs.d1v.ai`) calls your app's HTTP routes later. Pick:

- **Delayed job**: one call at a time or after a delay, retried until a 2xx
  (reminders, follow-ups, "expire this in 24 h"). Schedule it from server code
  with `POST $D1V_JOBS_API_URL/jobs` (`path`, `delay_seconds` or `run_at`,
  `body`, `idempotency_key`). Spec: https://jobs.d1v.ai/openapi.json
- **Cron**: the same route on a schedule (cleanup, digests, syncs). Declare it
  in `d1v.json`.
- **Neither**: work that finishes within the request, or that a user action
  already triggers. Do not add jobs for that.

New projects have Jobs on already. For older ones you do not need to do
anything: the first `d1v cron` / `d1v jobs` command in the project directory
enables it (free) and writes `D1V_JOBS_API_URL`, `D1V_JOBS_TOKEN` and
`D1V_CRON_SECRET` into `.env`. `d1v project ensure jobs` does the same explicitly.

`D1V_JOBS_TOKEN` is the project's live token (`jobs_live_…`), the same in
every environment; there is no test token. Every delivery counts toward the
plan (free: 30,000 a month). `path` resolves against the production URL; to
call the development app pass a full `--url` on its host, or give a cron
`target: "development"`. `D1V_CRON_SECRET` signs every delivery. Both are
server-side secrets. An old `.env` with a `jobs_test_…` token gets
`UNAUTHORIZED`: run `d1v pull`.

Declare crons in `d1v.json` at the project root. Every `d1v deploy` (preview or
prod) applies them after a successful deploy, so they ship with the route that
serves them; `--no-cron-sync` skips that. Sync replaces only crons from
`d1v.json`; dashboard/API crons are kept. An empty `"crons": []` removes them.

```json
{ "crons": [
  { "name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *" },
  { "name": "digest", "path": "/api/cron/digest", "schedule": "0 9 * * 1", "timezone": "Asia/Shanghai" }
] }
```

```bash
d1v cron sync --dry-run --format json   # validate + diff before deploying
d1v cron sync --format json             # apply now without deploying, then check the routes
d1v cron check --format json            # check every enabled cron's route; or: check <id|name>
```

`d1v cron check` sends one request without credentials to each cron's route.
A check is `ok` when the route answered 401 or 403; otherwise `problem` is
`not_found`, `method_not_allowed`, `open` (the route answers unsigned
callers: add the verification below), `redirect`, `server_error`,
`unreachable`, `no_base_url` or `unexpected_status`, with a `hint`. It exits
1 when any check failed; the JSON on stdout is the same `{ ok, checks }`
either way. `d1v cron sync` runs the check after syncing and puts it under
`"checks"` in its JSON; a failing check does not fail the sync (`--no-check`
skips it). `d1v deploy` syncs but does not check, since the new deployment
may not be live yet: run `d1v cron check` once it is.

Schedules: 5-field cron, `@hourly|@daily|@weekly|@monthly`, or `every 5m`.
Optional per cron: `target` (`production`|`development`), `method`
(`POST`|`GET`), `body`, `retry` (default false: one attempt). Also
`d1v cron ls|add|update|rm|run`; `update`, `rm`, `run` and `check` take a
cron's id or its name.

Every route that receives a delivery must:

1. Verify it: `Authorization: Bearer $D1V_CRON_SECRET`, or `X-D1V-Signature:
   t=<unix>,v1=<hex>` where `v1 = HMAC-SHA256(D1V_CRON_SECRET, t + "." + rawBody)`
   and `|now - t| <= 300`. Reject otherwise with 401.
2. Be idempotent: delivery is at least once; dedupe on `X-D1V-Job-Id`.
3. Return 2xx on success. Non-2xx or a timeout (30 s) is retried; `410 Gone`
   stops retries. Redirects count as failures.

Test loop (the route must be deployed first, e.g. `d1v deploy preview`; use
`--url` with the preview/development host, or `--path` once it is in production):

```bash
d1v jobs schedule --url https://<dev-host>/api/jobs/remind --delay 10s --body '{"id":1}' --format json
d1v cron logs --format json                  # status, error, responseSnippet per attempt
d1v cron logs --status failed --format json
d1v jobs get <job_id> --format json          # also: ls, cancel <id|--key>, replay <id>
```

The token comes from `--token`, `D1V_JOBS_TOKEN`, `.env.local`, `.env`, or the
project env (logged in). Worker errors in JSON mode have `kind: "jobs_api"`
and string codes: `HOST_NOT_ALLOWED` (`details.allowedHosts`), `PLAN_LIMIT`
(`details.limit/value/plan`), `RATE_LIMITED`
(`details.retry_after`), `UNAUTHORIZED`, `NOT_FOUND`; follow `hint` when
the error has one; `JOBS_TOKEN_MISSING` means run
you are not logged in or not in a project directory (pass `--project-id`). Do not retry `PLAN_LIMIT` or `QUOTA_EXCEEDED`.

## Deployments

Create a preview with the explicit command when a project ID is known:

```bash
d1v deploy preview <project_id> --format json
d1v deploy status <project_id> --format json
d1v deploy history <project_id> --environment preview --format json
```

Inside a bound git workspace, `d1v deploy preview|prod` (and `d1v --preview`)
first commits and pushes local changes, uploads `.env` keys that the cloud
project does not have yet (platform-managed keys are never uploaded: anything
starting with `D1V_`, `DATABASE_`, `PAY_`, `STORAGE_`, `RESEND_`, `NEON_` or
`PG`, so do not give your own variables those prefixes; changed values need
interactive confirmation), and
then deploys the pushed commit from GitHub without the cloud container. Pass
`--remote-workspace` to deploy the cloud workspace's code instead. If the push
is rejected, run `d1v pull` and retry; never force-push.

`d1v deploy preview` waits for the deployment's terminal state. Report success
only when it returns READY, and use its `production_url` when present, otherwise
its `vercel_url`. On failure, report the error and deployment ID without
repeating the request automatically.

`d1v --preview` (or `d1v --prev`) is the current-directory shortcut. It may
prompt to select or create a project and write the resulting project binding;
use it only when the user wants that local-directory workflow.

For production, first explain the pending operation and then require a clear
user confirmation in an interactive terminal:

```bash
d1v deploy prod <project_id>
```

The CLI shows release preflight information, prompts for relevant environment
decisions, creates an idempotent release, and waits for its terminal state. It
rejects non-interactive production releases. On failure, report the release
phase, error code, and message. The `d1v --prod` shortcut follows the same
confirmation and release flow for the bound current directory.

## Errors in JSON mode

With `--format json`, failures print one JSON object to stderr and exit
non-zero, including invalid arguments:

```json
{"error": "...", "kind": "api", "code": 404, "status": null, "details": null, "hint": null, "exit_code": 1}
```

Branch on `kind` (`usage`, `not_logged_in`, `token_expired`, `api`,
`http_status`, `network`, `config`, `jobs_api`, `validation`, ...) and `code`, not on the message text.
Exit codes: 2 usage/canceled, 3 network, 4 not logged in.

## Efficient agent loop

1. `d1v auth status --format json`; if not logged in, ask the user to run `d1v auth login`.
2. New app: `d1v create <name>`; existing project: `d1v init . --project-id <id>`.
3. Read `AGENTS.md` and `docs/` in the template, then `.env` comments for what each key is.
4. Develop and test locally (`pnpm dev`, `pnpm test`, `pnpm typecheck`).
5. `d1v deploy preview --format json` and check the returned URL.
6. Production only after the user confirms: `d1v deploy prod <project_id>` in a terminal.

## Local runtime

```bash
d1v runtime doctor --format json
d1v agent status --format json
d1v agent pair
d1v agent start
```

Do not silently switch a requested local runtime to cloud when it is
unavailable. Explain the runtime status and ask the user how to proceed.

## References

- https://github.com/d1vai/d1v-cli
- https://www.d1v.ai/cli-install
- https://www.d1v.ai/docs/cli
- https://www.d1v.ai/openapi
- https://www.d1v.ai/docs/environment
- https://www.d1v.ai/llms.txt
