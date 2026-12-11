# Goal: Local daemon (`d1vd`) for the native macOS workbench

## Current Execution

- Goal: run coding-agent sessions on the user's Mac behind a Unix-socket protocol,
  with one task model so every background task is visible, tagged with its origin.
- Background: product plan in `d1v_sever/docs/architecture/d1v-mac-local-workbench-plan.md`;
  engineering contract in `docs/local-daemon/ARCHITECTURE.md`.
- Selected validators: `@session-runtime-qa`, `@cli-ux-qa`, `@cli-json-qa`.
- Todo:
  - [x] Protocol (`d1v-proto`) and interfaces (`d1v-core`).
    - Evidence: `cargo build --workspace` passes.
  - [x] `d1v-store`: SQLite implementation of `Store`.
    - Evidence: `cargo test -p d1v-store` (20 passed), including the query-plan
      test that rejects full scans and the version-1 upgrade test. One writer
      plus a read-only pool; `benches/store.rs` measured 8 readers at 5,352
      event pages/s (720 before the split) and writer p99 1.12 ms under mixed
      load (11.9 ms before).
  - [x] `d1v-tasks`: process-group supervisor, wake notes, reclaim after restart.
    - Evidence: `cargo test -p d1v-tasks` (41 passed). Resource sampling reads
      `libproc` directly: 12 µs per process group against 62.9 ms for the
      former `ps` + `lsof` (`benches/sampler.rs`).
  - [x] `d1v-tools`: read/write/edit/patch/glob/grep/shell/todo, permissions, sandbox.
    - Evidence: `cargo test -p d1v-tools` (73 passed).
  - [x] `d1v-agent`: OpenAI-compatible client, turn loop, compaction, subagents.
    - Evidence: `cargo test -p d1v-agent` (46 passed).
  - [x] `d1v-daemon`: socket server, hub, approvals, session runner, `d1v daemon`.
    - Evidence: `cargo test -p d1v-daemon` (2 unit + 5 end-to-end over the real
      socket with a scripted model: approval before a command, rejection,
      fail-closed with no client listening, a background task waking its
      session, refusal before `hello`). `d1v daemon run|status|tasks` checked by
      hand against a running daemon, text and `--format json`.
  - [x] The Mac app's client drives a real `d1vd`.
    - Evidence: `LocalDaemonIntegrationTests` in `d1vai_app/apple` passes with
      `TEST_RUNNER_D1VD_BIN` set (create, send, approve, tool result, task
      tagged with its session, tail, rename, archive).
  - [ ] Validators (`@session-runtime-qa`, `@cli-ux-qa`, `@cli-json-qa`) have not
    run yet.
  - [ ] Not built yet: session bus tools, worktrees, undo over RPC, MCP client,
    Codex / Claude Code engines, Chrome bridge, simulator tools, Responses and
    Anthropic protocols, keychain storage for provider keys.

---

# Goal: Make `d1v init` environment-first, resumable, and deployment-explicit

## Current Execution

- Goal: detect an existing `D1V_PROJECT_ID` before any upload, repair only
  missing selected development integrations, and otherwise default to an
  environment-only project rather than importing local files.
- Background: local import currently waits for integration setup in one 30s
  request and implicitly queues deployment, so a timeout loses the project
  binding and causes repeated uploads.
- Selected validators: `@cli-ux-qa`, `@cli-json-qa`, `@api-backend-qa`,
  `@project-lifecycle-qa`, `@docs-adoption-qa`.
- Todo:
  - [x] Extend the existing-project integration API to provision all five
    services idempotently and report per-service status.
    - Evidence: `ensure` now accepts/returns PAI, storage, Pay, database, and
      Resend; the Rust client contract test validates the exact request body.
  - [x] Add explicit local-import deployment scheduling and separate import,
    binding, provisioning, and local `.env` synchronization.
    - Evidence: `auto_deploy=false` suppresses the local-import fallback task;
      CLI persists the binding before provider setup and syncs secrets only via
      the protected environment export endpoint.
  - [x] Redesign CLI init mode/service prompts and non-interactive flags around
    existing project detection and resume behavior.
    - Evidence: new `--mode` supports environment-only, import-auto-deploy,
      and import-no-deploy; an existing `.env` project ID bypasses the mode
      prompt and asks only about missing service keys.
  - [x] Add focused API/backend/CLI tests, docs, formatter, test, help, and
    JSON output validation with recorded evidence.
    - Evidence: `cargo fmt --all -- --check`; `cargo test` (167 CLI + 2 binary
      tests); focused API integration contract test; valid JSON init dry run;
      and backend dev-environment tests (7 passed) all passed.

### Validator Handoff

- Result: passed for repository-scoped implementation.
- Checked: existing-project detection/resume, service-key selection, all-service
  provisioning contract, import deployment selection, `.env` merge, JSON
  output, help, Rust tests, and backend development-environment tests.
- Passed: all checks above.
- Failed: none.
- Not checked: live external provisioning or GitHub import, which would create
  cloud resources.
- Risk: provider calls can outlast ordinary HTTP requests; init must retain a
  completed import binding before later provisioning errors are returned.
- Plan update: complete; CLI requests now allow up to five minutes for remote
  import/workspace creation, while provisioning failures remain resumable.

### Authentication Correction

- Result: passed.
- Checked: a real protected `d1v user info --format json` request now succeeds
  with the config credential; the original direct-upload output was the older
  installed init behavior, which did not load a token before its cloud request.
- Passed: `auth status` now loads the saved credential and verifies it against
  the API, reporting a stable `invalid` state only for explicit auth failures;
  `cargo test` passed with 168 CLI unit tests and the backend target suite
  passed with 7 tests.
- Failed: none.
- Not checked: a live `init`, because it creates provider resources.
- Risk: a revoked credential will now correctly require `d1v auth login`; the
  CLI intentionally does not delete it until a user explicitly logs out or
  completes a replacement login.

### Current Execution

- Goal: display the authenticated user's email (falling back to slug) in
  `d1v auth status` after the server validation succeeds.
- Selected validators: `@auth-state-qa`, `@cli-json-qa`, `@cli-ux-qa`.
- Todo:
  - [x] Populate the existing status identity field from `/api/user/info`.
    - Evidence: verified status uses nonempty email first and falls back to slug.
  - [x] Cover text and JSON output, then format, test, and install the CLI.
    - Evidence: focused auth suite passed (9 tests); formatter and diff checks
      passed before release installation.
