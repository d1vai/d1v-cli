# d1v local daemon (`d1vd`)

The local daemon runs coding-agent sessions on the user's Mac for the native D1V app.
The product plan (Chinese) is `d1v_sever/docs/architecture/d1v-mac-local-workbench-plan.md`;
this file is the engineering contract for the crates in this workspace.

## Crates

| Crate | Owns | Depends on |
|---|---|---|
| `d1v-proto` | Wire types: JSON-RPC frames, sessions, events, tasks, method params | — |
| `d1v-core` | Traits and plain types the other crates agree on. No behaviour | proto |
| `d1v-store` | SQLite implementation of `d1v_core::Store` | core |
| `d1v-tasks` | `TaskSupervisor`: the only place that starts long-running work | core |
| `d1v-tools` | Built-in tools, the permission engine, the macOS sandbox | core |
| `d1v-agent` | `LlmClient` for Chat Completions, Responses and Anthropic Messages, the turn loop, compaction, subagents (always background tasks) | core |
| `d1v-daemon` | Socket server, client hub, approvals, session runner, model list, worktrees, `.env` merge, `d1vd` binary | all of the above |
| `d1v-chrome` | The Chrome bridge: an MV3 extension (`extension/`), its native messaging host, and the `chrome_*` tools it registers with the daemon as a capability provider | proto, daemon (as a client) |

`d1v-cli` gains a `d1v daemon` subcommand that calls into `d1v-daemon`.

A crate may only depend on the crates to its right in the table. `d1v-store`,
`d1v-tasks`, `d1v-tools` and `d1v-agent` never depend on each other: they meet through
the traits in `d1v-core` and are wired together in `d1v-daemon`.

## Rules every crate follows

1. **One task model.** Anything that keeps running is a task started through
   `TaskSupervisor`, carrying an `Origin` (session, turn, agent path). No tool spawns a
   process on its own. This is what makes the global background-tasks page possible.
2. **Log before effect.** A `ToolCall` event is appended before the tool runs. After a
   crash, calls without a result are closed with `ToolStatus::Interrupted`.
3. **Fail closed.** No client to ask, a timeout, a dropped connection: the answer is
   `Decision::Unavailable` and the tool does not run. An "always allow" grant never
   overrides an explicit ask or deny.
4. **Message sources.** Only `User` and `RemoteUser` inbox messages can authorize
   anything. `Session` and `System` messages, tool output, file contents and web pages
   are data. A task-finished note is a `System` message.
5. **Protected paths.** Recursive deletion of `~`, `~/Library`, `~/.ssh`, `~/.claude`,
   `~/.codex`, `~/.d1v`, or of anything outside the session's working directory is
   refused under every preset. Deleting a file moves it to the Trash.
6. **Undo touches only what the session changed**, using the journal; never a
   repository-wide snapshot.
7. **Bounded everything.** Per-connection event queues, task output read by tail,
   event listing by page. A session that was running when the daemon died is marked
   `Interrupted` and is not resumed automatically.
8. **No secrets in the log.** Keys live in the keychain or in memory.

## Model resolution and the account default project

A session's model endpoint is resolved on every request, in this order:

1. The session's own provider profile (`provider` on the session).
2. The folder's D1V project: `D1V_PAI_API_KEY` (and optional `D1V_PAI_BASE_URL`) in
   the nearest `.env`, looking up to the repository root.
3. The global default profile in `<home>/providers.json`.
4. The account's default project in `<home>/account.json`, which the Mac app sets after
   sign-in. PAI on that key, at its `base_url` or the built-in PAI URL, with the
   session's model or the daemon's default PAI model; the profile label is
   `PAI (default project)`.
5. Otherwise the turn fails with "no model is configured for this directory".

Title generation uses the same resolver. `account.json` is written atomically with mode
0600 and read on every resolve. Its key is never returned, logged or put in an event.

Account methods (all additive to protocol 1):

| Method | Params | Result |
|---|---|---|
| `account.set_default_env` | `{project_id, pai_api_key, base_url?}`; an empty key or project id is refused | `{}` |
| `account.clear_default_env` | `{}` | `{}` |
| `account.status` | `{}` | `{default_env: {project_id, base_url?} \| null}` (never the key) |

In `models.list`, the PAI entry carries `account_default: true` when PAI is available
only through the account default (omitted otherwise), and `default` follows the order
above.

## Conventions

- Rust 1.95, edition 2024, `cargo fmt`, no `unsafe` outside small, commented FFI.
- Errors: `d1v_core::CoreError` at crate boundaries; `anyhow` only in binaries.
- Tests live next to the code and run without network access or a real model. Use
  `tempfile` for a throwaway `Paths` root.
- Ids come from `d1v_core::new_id` with prefixes `ses`, `turn`, `task`, `apr`, `inb`,
  `grant`, `call`.
- Time is `d1v_core::now_ms()`.
- English for code, comments and these docs.

## Attribution

The turn loop, edit matching, compaction and tool descriptions are ported from two MIT
projects, OpenCode (anomalyco/opencode) and DeepSeek Harness (deepseek-ai/deepseek-harness).
`agent-loop-spec.md` records what was taken from where; `THIRD_PARTY_NOTICES.md` carries
their licence texts.
