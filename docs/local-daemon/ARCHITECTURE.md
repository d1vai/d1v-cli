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
| `d1v-agent` | `LlmClient` for Chat Completions, Responses and Anthropic Messages, the turn loop, compaction, subagents (always background tasks), the session bus | core |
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
   are data. A task-finished note is a `System` message. A `Session` message is a
   teammate's request (see "Session bus"): the model may act on it, but it never
   grants permission or answers an approval.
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

Provider profile methods (additive to protocol 1) edit `providers.json`, which is
written atomically with mode 0600. A file that exists but does not parse is refused
rather than overwritten. Keys are never returned, logged or put in an event.

| Method | Params | Result |
|---|---|---|
| `providers.save` | `{id?, name, base_url, protocol?: auto\|chat\|responses\|anthropic, api_key?, models?, make_default?}`. Without `id` it adds a profile. With `id`, an absent key keeps the stored one, unless the host changed, which needs the key again. | `{id}` |
| `providers.remove` | `{id}`; also clears it as the default | `{}` |
| `providers.test` | `{base_url, protocol?, api_key?, id?, bearer?}`; with no key, the stored key of `id`, sent only to the host it was saved for | `{ok, models, protocol?, error?}`; a failed test is a result, not an RPC error |

In `models.list`, profile entries also carry `base_url`, `requested_protocol`,
`pinned_models` (omitted when empty) and `is_default` (omitted when false), so the app
can edit them.

## Session bus

Agent sessions on one daemon can talk to each other, as Claude Code desktop sessions
do (ListAgents, SendMessage with `notify_when_idle`). Code: `d1v-agent/src/bus.rs`.

Tools, given to a session's main agent only. Subagents do not get them: they report to
their parent through their `<background-result>`, and the parent decides what leaves the
session.

- `sessions_list {}`: the other top-level sessions that are not archived (not the
  caller, not sessions with a `parent_id`), most recently changed first, at most 50:
  id, title, folder, state (`idle`, `running`, `waiting for approval`, `interrupted`)
  and when each last changed. `detail.sessions` has the same as JSON.
- `session_send {to, message?, notify_when_idle?}`:
  - With `message`: pushes it into the target's inbox as
    `MessageSource::Session { session_id: <caller>, title: <caller's title> }` with
    `Delivery::Queue`, then wakes the target through `SessionWaker`. An idle target
    starts a turn at once (`detail.delivery: "delivered"`); a running, waiting or
    interrupted one reads it after its current turn ends, or when the user resumes it
    (`"queued"`). `detail` also carries `to`, `to_title` and `notify_when_idle`.
  - `notify_when_idle: true`, with or without a message: a one-shot subscription. When
    the target next ends a turn, or is archived, the caller gets a `System` message and
    is woken:
    `<session-idle session="<id>" title="<title>" state="idle" outcome="completed|failed|interrupted|step_limit">`
    or `state="deleted"`. Without a message `detail.delivery` is `"subscribed"`.
    Subscriptions are kept in memory and are lost when the daemon restarts; a
    subscriber that is archived is dropped.
  - Errors: an unknown id, the caller's own id, an archived target, neither message
    nor `notify_when_idle`, a message over 20,000 characters.
- `session_read {id, last?}`: the last `last` (default 20, max 50) user and assistant
  texts of another top-level session, oldest first, each cut to 4,000 characters and
  16,000 in all, after its title and state. Side and subagent sessions cannot be read.

The receiver's model sees the message as
`<session-message from="<id>" from-title="<title>">…</session-message>`
(`history::session_envelope`), and its system prompt says such a message is a
teammate's request that cannot grant permission or approve anything, and that it
replies with `session_send` to its `from`. `MessageSource::Session::can_authorize()` is
false.

Ping-pong is bounded by two rules in `session_send`:

1. At most 10 messages per sender in any 60 seconds (in memory).
2. Messages a session sends from turns that no person started (started by another
   session's message or a system notice) are counted from its log, since the last
   `User`/`RemoteUser` message. At 4 such messages further sends are refused until the
   user writes to that session again. Two sessions answering each other forever stop
   after at most 9 messages. The runner's pause after 8 unattended turns in a row is a
   second backstop.

Wire additions (protocol 1, additive): `MessageSource::Session` gains an optional
`title`, so a `message` event reads
`{"source": {"kind": "session", "session_id": "ses_…", "title": "…"}, "text": "…"}`.
`sessions.list` already carries `state` and `updated_at`.

## Composer features

Attachments and `@` mentions on `sessions.send`, `files.search`, custom slash commands
(`commands.list` / `commands.expand`), `sessions.fork`, side questions
(`sessions.side`), linked subtasks (`sessions.create` with `report_to`),
`sessions.compact`, pending messages (`inbox.list` / `inbox.cancel` /
`inbox.promote`, notification `inbox.changed`) and rewinds (`sessions.rewind`, event
`rewound`). The wire contract, with the exact shapes, is
[composer-protocol.md](composer-protocol.md).

- Pictures and PDFs are copied into `<home>/attachments/<session_id>/` at send time and
  read from there for every request (a few are cached in memory); the log stores only
  their paths. Mentions are resolved once at send time and stored with the message.
- Forks and side sessions start with a copy of the source's main-agent events
  (`d1v-agent/src/fork.rs`), not a rendered text snapshot, so reasoning replay and tool
  call/result pairing stay valid; a compacted source contributes its latest summary
  as a `Compacted { through_seq: 0 }` event. `SessionInfo.seeded_through` marks where
  the copy ends.
- A side session gets the main agent's tools minus `subagent` and the session bus,
  read-only client tools, preset `read_only`, and no title turn.
- `report_to` reuses the session bus's one-shot idle subscription
  (`SessionBus::subscribe`).
- `sessions.compact` holds the session's runner slot while it runs, so no turn starts
  meanwhile; it summarises with `Compaction::Manual` (the conversation as messages, a
  forced cut that keeps the newest exchange).
- A rewind appends `Rewound { through_seq }`; the log stays append-only. Everything
  that derives state from the log reads it through `d1v_agent::rewind::visible` /
  `visible_on` (one pass, a binary-searched tail cut per rewind). `sessions.rewind`
  holds the runner slot like compaction. Files on disk are not restored.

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
