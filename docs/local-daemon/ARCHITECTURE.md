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

## Handshake

Every connection starts with `hello` (`{protocol, client, client_version}`); anything
else before it is refused with `version_mismatch`, as is a different `protocol`. The
result is `{protocol, daemon_version, pid, methods?}`. `methods` (additive to protocol 1)
is every method the daemon dispatches, sorted, `hello` included, so a client can hide
what this daemon lacks before calling it. Daemons that predate it leave it out; a client
then treats `method_not_found` as "this daemon is older" (see
[composer-protocol.md](composer-protocol.md)), and starts afresh after each reconnect.
The list is `DISPATCHED` in `d1v-daemon/src/rpc.rs`; a unit test there reads the arms of
`Rpc::handle` and fails when the two differ, and the e2e test
`hello_lists_every_method_the_daemon_answers` calls every listed method.

## Local desktop agents

Open the model menu in a local session. Installed Codex, Claude Code, Copilot
OpenCode and CodeBuddy CLIs appear alongside PAI and saved profiles. Sign in using each
product's CLI first. A desktop chat app by itself does not provide a CLI login.
OpenCode models retain their full provider path, including DeepSeek and OpenRouter.
On macOS, D1V also finds the light CLI bundled by WorkBuddy at its standard Applications
location. A standalone CodeBuddy CLI on PATH takes priority. Choose CodeBuddy · WorkBuddy
and its Default model to use the account's own model setting. The standalone CLI can sign
in through `/login`. D1V does not extract WorkBuddy credentials or query CodeBuddy quotas.
Use Settings → Model Providers → Local agent usage to request a new snapshot.
The D1V wallet remains in Account.

Every agent runs as the complete agent it is (`d1v-daemon/src/acp_agents.rs`). One D1V step is one
whole turn of it: it works in the session's folder with its own prompt, tools, skills and
conversation, D1V records what it does as `shell`, `edit`, `write` and `read` calls, and what it asks
permission for becomes an approval under the session's preset. When nobody can answer, that is a
refusal. D1V's prompt is not sent, credentials are never read, and the settings of the user and the
project are never changed. Agents are not used for titles or compaction. A side chat is read-only.

The shared code speaks the Agent Client Protocol. Each agent has a file that says how it is started
and what differs (`d1v-daemon/src/whole.rs` is the interface): `copilot.rs` (`copilot --acp`),
`codebuddy.rs` (`codebuddy --acp`), `opencode.rs` (`opencode acp`), and with a protocol of their own
that is translated `claude_code.rs` (`claude -p` with stream-json both ways), `codex.rs`
(`codex app-server`) and `zcode.rs` (`zcode app-server --stdio`). Antigravity (`agy acp`), DeepSeek
Harness (`dsh --profile acp`) and MiniMax Code (`mcode acp`) are in `acp_agents.rs` itself. Google's
terms allow a third-party interface around the unmodified CLI over this protocol, and forbid using it
as a bare model behind another agent's loop.

Starting an agent takes one to several seconds, so its process is kept after a turn that ended by
itself, and the next message of the session goes to it (`Warm` in `acp_agents.rs`). It is kept for ten
minutes (`D1V_AGENT_IDLE_SECS`, `0` turns this off), at most four at a time, and only while what it was
started with is unchanged: folder, permissions, model, account and the tools D1V lends it. It stops
with its session's archive and with the daemon, and a turn that fails or is cancelled drops it. Between turns its
connection to D1V's tools opens nothing.

A message sent to be read now reaches a running turn of Claude Code (one more line of its input) and
of Codex (`turn/steer`); one that comes as the turn ends is answered as part of it. The other agents
take one message a turn and read it in the next.

`<agent id>.json` in the daemon's folder maps sessions to the agents' conversations. After a switch of
model provider or a rewind the agent is told what it has missed, or a new conversation starts from the
transcript.

Ask means that a change or command is asked about before it happens. That differs per agent and has
changed between releases, so check it on disk, not by what the agent says, when one is updated:

- Claude Code: `--permission-prompt-tool stdio`. Accept edits does not use its `acceptEdits` mode, which
  also lets some file commands through. Read-only leaves only reading tools and turns off hooks,
  subagents and the user's MCP servers. Rules and hooks in the user's own settings apply without a
  question. Those of a project only in a folder the user has told Claude Code to trust, since `-p` does
  not ask; its `CLAUDE.md` is passed on either way. Background tasks and schedules are off: nothing
  may run or ask between turns.
- Codex: approval policy and sandbox are sent with every thread and turn. Except in full access, the
  user's rules (`~/.codex/rules`), MCP servers set to `approve` and permission hooks are set aside, as
  they would let commands run outside the sandbox without a question. A turn is refused where that
  cannot be done: a trusted project with `.codex/rules`, or rules together with a sign-in kept in the
  keychain.
- Copilot: a hook of ours, loaded for the process only (`copilot-plugin/` in the daemon's folder), asks
  even about what the user once allowed for good.
- CodeBuddy: rules that everything has to be asked about, given when it starts.
- OpenCode 2.5 or later: a background service does the work, so our environment does not reach it, and
  `OPENCODE_CONFIG_CONTENT` loses against the project's settings. A policy file named by
  `OPENCODE_CONFIG` (`opencode/` in the daemon's folder) does hold; nothing runs before it is in
  effect. A policy in the user's global settings that allows tools cannot be overruled: such turns are
  refused except in full access.
- Plugins and hooks a project brings for Copilot, CodeBuddy and OpenCode are loaded by the CLI itself,
  as when it is used in a terminal. Only open folders you trust.

D1V lends the agents what only it has (`agent_tools.rs`): background tasks shown in D1V, other
sessions, and the tools of connected clients such as the browser and the simulator. The agent starts
`d1vd --agent-tools <file>` as an MCP server. The file, readable by this user only, holds a key for
this session and this turn. Calls pass D1V's own permission check, so the agent's question about the
same call is answered with yes and the user is asked once. Copilot gets no tools for other sessions:
with more than a few it hides them all behind a search that its small models do not manage.

Files an agent's edit tools change are in the file journal (`turn_files.rs`), so a rewind restores
them. What a file held before comes from the moment the call was announced, the state at the start of
the turn or the reported diff; where these do not settle it the file is skipped with
`content_missing`. Changes by shell commands are only counted.

- DeepSeek Harness decides by its sandbox what needs permission, set by `DSH_PERMISSION_MODE` when it
  starts: `read-only` for the ask and read-only presets, `workspace-write` for accept-edits (changes
  and commands inside the folder run without a question), `danger-full-access` for full access. Every
  new session of it is written to disk, so the model list is read with a patch that puts the sessions
  in a temporary folder. The desktop app brings `dsh` along; it is found there too.
- MiniMax Code gets its permissions from D1V when a turn starts (`permissionMode`, which holds for that
  process and leaves the user's setting alone); nothing runs if it does not accept them. Checked with
  0.9.2: even in its Ask mode it writes in the session's folder and in temporary folders, and runs
  commands it takes for harmless (`touch`, also outside the folder, and `git commit`), without a request.
  Its plan mode runs such commands too. So D1V refuses the ask and read-only presets for it. It does
  ask for network commands, inline scripts and files written elsewhere. It takes 5 to 9 seconds to
  start, so its model list is kept for 10 minutes. It shares the sign-in of the desktop app, which
  does not bring the command along. Questions with several answers arrive as requests for permission
  and are declined, never answered for the user.
- ZCode has a protocol of its own, which its desktop app drives and which can change with a release.
  `d1v-daemon/src/zcode.rs` renames its frames to those of the Agent Client Protocol; written against
  CLI 0.18.4 (app 4.2.1). D1V runs the app's bundled CLI under Node, using the bundled runtime
  when available or a local Node installation. Discovery never starts the desktop executable. The modes
  are `build` (ask), `edit`, `plan` (read-only) and `yolo` (full access). It reads the user's model
  providers and their API keys itself. For the plans of a Z.ai or BigModel account it asks its host
  for the sign-in, which D1V refuses instead of reading ZCode's credentials, so only models with an
  API key work. It is not started while no model provider was ever set up.
- None of these three has a way to read its limits, so `usage.list` only says whether it is signed in.

| RPC | Example parameters | Effect |
| --- | --- | --- |
| `models.list` | `{"include_agents":true}` | Adds `kind: "agent"` entries to the regular catalogue. No provider profile is created. |
| `sessions.update` | `{"session_id":"…","provider":"agent:opencode","model":"deepseek/chat"}` | Sets the route for subsequent messages. Use an ID returned by the catalogue. |
| `sessions.update` | `{"session_id":"…","plan":true}` | Starts planning: until `false` is sent, the session only reads, whatever its preset, which stays as it is. Refused while a turn runs, for side questions and for agents that cannot be held to reading. The reply is the session; a daemon from before planning ignores the field, so check `plan` in it. The plan comes as assistant text between `<proposed_plan>` and `</proposed_plan>` lines, and `turn_started` has `"plan":true`. To approve, send `plan: false`, then a message. |
| `sessions.send` | `{"session_id":"…","text":"Continue","target":{"provider":"agent:opencode","model":"deepseek/chat"}}` | Atomically rejects a mismatched selection before enqueue. Older clients may omit target. |
| `usage.list` | `{}` | Returns providers with id, name, account, accounts, status and windows. Each window contains a label and used percentage, `group` where groups of models have separate limits (Antigravity, read with its own `agy usage --json` at most every 2 minutes), and `left` and `total` where the provider counts credits. Missing data has an empty list and a status: `denied`, `no_credentials`, `not_installed`, `no_plan` (signed in, without the plan), `signed_in` (works, but the provider has no limits to report), `rate_limited` (asked too often) or `unavailable`. The last two keep the last numbers, when there are any, for up to 3 hours. `command_dir` is the folder of the agent's command, which may be inside an app (Codex in ChatGPT). Codex is asked for its limits itself (`codex app-server`) when its login file cannot be read or is refused. OpenCode adds `connected` (ids of everything it is signed in to) and `week` (`tokens` and `cost` it recorded locally in 7 days). Local clients can pass `{"include_accounts":true}` to also receive `account_usage` rows for the other completed Codex and Claude Code accounts. Reading these rows does not change the active account. |
| `account.switch` | `{"id":"codex","account":"work"}` | Chooses a device-wide CLI home for future launches. Returns a conflict while a matching session is running or waiting. |

The inbox saves the explicit provider and model with each entry. Consecutive
messages with the same route can be batched. A different route waits for the
next turn, including when sent as steering. Model changes leave the current
main loop on its original route. Permission changes still apply immediately.
Failure pauses automatic queue advancement. Codex and Claude receive explicit
model flags. Copilot and OpenCode 2 use ACP model selection before the prompt.
OpenCode 1 uses the run command with the selected provider/model.

The default account uses the CLI environment. To add a separate account, initialize
a dedicated CLI home under `<daemon root>/accounts/codex/work` using CODEX_HOME,
or `<daemon root>/accounts/claude/work` using CLAUDE_CONFIG_DIR. Sign in there
with the corresponding CLI. Refresh usage to see the directory name in settings.
Use simple directory names such as work or personal. Select default to return
to the system login. D1V stores the selected name and never copies the token.
A separate Claude home using only a custom Keychain item may lack usage data.

OpenCode Go usage checks D1V_OPENCODE_GO_KEY in the daemon environment, active
SQLite credentials, auth.json and OPENCODE_API_KEY, in that order. The first
matching credential is used. A denied response is shown as denied. There is no
browser-cookie import or Console balance scraping. Codex and Claude use existing
OAuth logins. Copilot tries its CLI quota RPC first. Refresh expired credentials
through the vendor CLI. The app never receives the raw upstream response.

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

A bare session (`sessions.create` with `bare`, shown as `SessionInfo.bare`) skips step 2 and
reads no instruction files. The flag is set at creation, kept by forks and side questions,
and must be checked by anything else that reads configuration from the session's folder.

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

## Cloud Computer

The user's phones and tablets control this computer's sessions through a relay, end to end
encrypted. Off by default. The contract is [remote-control.md](remote-control.md), with
[remote-vectors.json](remote-vectors.json); the code is `d1v-daemon/src/remote/`:
`state.rs` (`remote.json`, 0600), `crypto.rs` (ids, pairing code, Noise), `policy.rs` (the
allowlist), `link.rs` (the relay websocket and the connections in it), `mod.rs` (the
service).

| Method | Who may call it |
|---|---|
| `remote.status`, `remote.enable`, `remote.disable`, `remote.set`, `remote.respond`, `remote.update_device`, `remote.remove_device` | this computer's own clients |
| `remote.self` | a connected device |

Notifications: `remote.changed` (to local clients), `remote.access_changed` (to the device
whose level changed).

- A device's connection is an ordinary hub `Conn` with a private `remote` field that only
  the link sets; it shares the socket's frame handling (`server::dispatch`).
- `Rpc::handle` passes every call of such a connection through `policy::admit` before
  dispatch. A method not listed there is refused, and `policy_tests.rs` fails until every
  new method of `DISPATCHED` has a decided level. Remote connections receive only the
  notifications listed in `hub.rs`.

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
  holds the runner slot like compaction. With `restore: "files"` or `"both"` it also
  takes back what the edit tools wrote (`d1v-tools/src/restore.rs` plans and applies one
  file, `d1v-daemon/src/restore.rs` orders and logs it): the plan is stored in
  `file_restores` first, every file is checked against the last content the session
  wrote and journaled again, and an unfinished plan is completed at the next start.
  Changes by shell commands have no record and stay.

## Windows

The daemon, the `d1v daemon` client commands and the Chrome bridge build and run on
Windows 10/11 (x64 and ARM64). The wire protocol is byte-for-byte the same; only the
transport, process control and a few file rules differ. Platform code lives behind one
interface per crate: `d1v_core::ipc` (transport), `d1v_core::secure` (owner-only
files), `d1v_core::shell` (shell choice), `d1v-daemon/src/sys.rs` (single instance,
stop requests) and `d1v-tasks/src/sys/{unix,windows}.rs` (process groups, sampling).

### Build

```
cargo build --release --locked -p d1v-daemon --bin d1vd --target <aarch64|x86_64>-pc-windows-msvc
```

Needs the VS Build Tools (MSVC for the target, Windows SDK). On ARM64 the C parts of the
TLS stack need clang: set `CC_aarch64_pc_windows_msvc` to the `clang-cl.exe` of the
Build Tools' LLVM component (`VC\Tools\Llvm\ARM64\bin`). `d1v-daemon/build.rs` embeds a
version resource with the SDK's `rc.exe` (`winresource`, a build-dependency only on a
Windows host; `RC_PATH` overrides the search): FileVersion and ProductVersion from the
workspace version, ProductName `D1V`, FileDescription `D1V local daemon`, InternalName
`d1vd`, OriginalFilename `d1vd.exe`. Cross builds from macOS or Linux get no resource.
`d1vd --version` prints `d1vd <version>` and exits 0 on every platform without
touching the local home or its lock.

### Endpoint

The local home (`D1V_LOCAL_HOME`, else `%LOCALAPPDATA%\ai.d1v\local`) picks the
endpoint, as it picks `<root>/run/d1vd.sock` on Unix:

```
\\.\pipe\d1vd-<key>
key = first 32 hex digits (lowercase) of SHA-256 over the UTF-8 key text
key text = the root made absolute (GetFullPathNameW), "/" replaced by "\",
           trailing "\" removed unless it is a drive root ("C:\"),
           ASCII letters lowered (Windows paths compare case-insensitively)
```

Test vector: `C:\Users\Ada\AppData\Local\ai.d1v\local` gives
`\\.\pipe\d1vd-ba88e30de3d9a8469d0cd331594e44c3`. A client either computes the same
(`d1v_core::Paths::endpoint`) or runs `d1vd --print-endpoint` with the same
`D1V_LOCAL_HOME`; the command prints the socket path on Unix.

- Security: the pipe's DACL is `D:P(A;;FA;;;<user SID>)` with the user as owner, and
  remote clients are rejected. The first instance is created with
  `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a second daemon on the same root fails with
  "already running". This does not stop squatting: the name is predictable, and any
  process in the session that creates it first keeps the daemon from starting (a
  denial of service, not prevented). A squatter running as another account, or as this
  user at a lower integrity level, still cannot talk to a client or the daemon: the
  server admits a client only when the client's process runs as the same user at an
  integrity level no lower than the daemon's and never below medium
  (`admits_client`); a client it cannot identify (`Peer::Unknown`: gone already, or an
  elevated client whose token an unelevated daemon may not read) is refused. Before
  sending anything the client checks, through `GetNamedPipeServerProcessId`, that the
  server runs as the same user at medium integrity or above (or at the client's own
  level when that is lower; `trusts_server`), and it
  refuses an endpoint that is not `\\.\pipe\…` (a server name other than `.` would
  sign in to another computer). The server's image is not checked: tests and
  embedders serve the pipe from their own process.
- Elevation: `d1vd` refuses to run elevated (exit 2, with the reason on stderr) unless
  `--allow-elevated` is given. An elevated daemon labels its pipe and stop event
  `S:(ML;;NWNR;;;HI)`, so the user's ordinary medium-integrity processes cannot open
  them, and refuses medium clients as above.
- Many clients: a fresh pipe instance is created before a connected one is handed out
  (up to 254 at once).
- Single instance: `<root>/run/d1vd.lock` opened with no sharing (Unix: `flock`).

### Stopping

There is no SIGTERM. The daemon stops cleanly on Ctrl+C, Ctrl+Break, console close,
logoff and shutdown, and on its stop event `Local\d1vd-stop-<key>` (same key; owner-only
DACL). The name is predictable: when the event already exists the daemon reuses it
only if its owner is the current user (one left by a daemon still shutting down);
otherwise it refuses to start rather than wait on an event someone else controls. A daemon started detached with no console, as the app starts it, is stopped by
setting that event: `d1vd --stop` (waits until the pipe is gone, exit 1 if nothing is
running) or `d1v_daemon::request_stop`.

### Tasks

Each task is created suspended in a new process group, put into its own Job Object
with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, then resumed, so every process it starts is
in the job from its first instruction.

| | Unix | Windows |
|---|---|---|
| Graceful stop | `SIGTERM` to the process group | `CTRL_BREAK_EVENT` to the group (through a briefly attached console when the daemon has none) |
| Hard stop | `SIGKILL` to the group | `TerminateJobObject` |
| Daemon exits | Tasks keep running unless `stop_tasks`; the next daemon adopts them | Tasks always stop (the job handle closes with the daemon, kill-on-close); nothing is adopted |
| Alive | `kill(-pgid, 0)` | the job has active processes |
| CPU | `/proc` or `ps` per group | job accounting (user + kernel time) |
| Memory | RSS summed over the group | working set summed over the job's processes |
| Ports | `/proc/net/tcp` or `lsof` | `GetExtendedTcpTable` listeners owned by the job's processes |
| Start token | `/proc` start time or `ps lstart` | process creation time |

A process that breaks away from the job (only possible with
`JOB_OBJECT_LIMIT_BREAKAWAY_OK`, which is not set) or a console program that ignores
Ctrl+Break still stops at the hard-stop step.

Every task gets `NoDefaultCurrentDirectoryInExePath=1` (after its own variables), so
cmd does not run a `git.bat` or `node.cmd` the agent left in the working directory in
place of the program on `PATH`.

### Shell

Order: Git Bash (`D1V_GIT_BASH`, next to `git.exe` on `PATH`, the usual install
folders; never the WSL launcher in `System32` or `WindowsApps`), PowerShell 7
(`pwsh`), Windows PowerShell 5.1, `cmd.exe`. Git Bash comes first because models
write POSIX shell best and the permission engine parses POSIX shell best.

Permission checks for commands on Windows (`d1v-tools/src/permissions.rs`, module
`windows`, and `d1v-tools/src/win_shell.rs`):

- Program names are read as Windows runs them: both separators, any case, trailing
  dots and spaces and the `PATHEXT` extension dropped (`C:\Git\usr\bin\RM.exe` is
  `rm`).
- `cmd /c …`, `powershell|pwsh -Command …`, `Invoke-Expression '…'` and `start …`
  inside a command are analysed in their own language; `-EncodedCommand`, `wsl`, and a
  command that is computed at run time ask under every preset.
- PowerShell and cmd command lines (the system shell when Git Bash is missing, or
  nested) are tokenized conservatively. `Remove-Item` and its aliases, `rd`, `rmdir`,
  `del`, `erase`, redirects and the copy, move and content cmdlets get the same target
  checks as POSIX `rm` and `>`, with `~`, `$HOME`, `$env:USERPROFILE`,
  `%USERPROFILE%` and `%HOMEDRIVE%%HOMEPATH%` read as the home folder, so a recursive
  delete of the home folder is refused in every spelling, as on macOS. Anything the
  tokenizer cannot read with certainty (script blocks, subexpressions, escapes, cmd
  parentheses and `^`, unknown variables in a target) and any delete or wipe word (`rm`,
  `rd`, `del`, `erase`, `Remove-Item`, `ri`, `cipher`, `diskpart`, `format`,
  `Format-Volume`, `vssadmin` …) asks even under full access, with no grant. Plain
  PowerShell and cmd commands run under full access and ask under every other preset.
- The refusals do not depend on which shell the checker assumes: every command is
  also read as Git Bash, PowerShell and cmd would read it, and what any of them would
  refuse is refused. A PowerShell or cmd command name met inside another shell
  (`Remove-Item` in Git Bash, after `env X=1`, inside `bash -c`) gets the PowerShell
  or cmd rules for its words, both as passed on and as the original text, because an
  alias, a wrapper or a different default shell can hand it to PowerShell or cmd.
- A share, device or NT path named anywhere in a command (`\\host\share`,
  `//host/share`, `\\.\…`) asks under every preset.

No sandbox, so no grants: there is no command sandbox on Windows, so a command the
user approves runs with all of the user's rights and could rewrite the daemon's own
state. Until there is one (`permissions::shell_grants_disabled`), shell commands on
Windows are approved one at a time: no "always allow" is offered, grants stored
earlier are not honoured, and the approval carries `"unsandboxed": true` (additive,
sent only when true) so the app can say why. macOS and Linux keep their grants.
Windows adds one sentence naming the shell to the shell tool's description and a
`Shell:` line to the environment block. On macOS and Linux both texts are unchanged.

- Git Bash runs `bash.exe <taskdir>/command.sh` (the same wrapper script as Unix).
- PowerShell runs `-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass
  -Command`, ending with an exit rule that maps `$?`/`$LASTEXITCODE` to the exit code.
- cmd runs `/d /s /c "<command>"`.

### Files

- Owner-only files (`.env` writes, `models.json`, secrets) get a protected DACL that
  grants only the current user (`D:P(A;;FA;;;<SID>)`); on Unix mode 0600.
- Atomic replace of an existing file uses `ReplaceFileW`, which keeps its ACL,
  attributes and streams; a new file is renamed into place. Edits keep CRLF as on
  every platform (the edit tool matches and writes line endings as found).
- `canonicalize` results drop the `\\?\` prefix when the short form means the same
  path; long paths keep it. Paths compare case-insensitively (as on macOS).
- Paths the daemon builds for the model and the app (mentions, command files) use `\`
  throughout.
- Git Bash paths (`/c/dir`) in commands are read as `C:\dir` by the permission engine;
  other MSYS mounts (`/tmp`, `/usr`) are not translated.
  Files named `CON`, `NUL`, `COM1`… are refused for writing. Drive roots, `%SystemRoot%`,
  Program Files, ProgramData and `AppData` are protected like `/` and `~/Library`;
  the Windows credential folders, browser profiles and PowerShell's PSReadLine
  history count as secrets.
- Also write-protected: `%LOCALAPPDATA%\ai.d1v` (the daemon) and `%LOCALAPPDATA%\D1V`
  (the app's settings), the Startup folder, PowerShell profiles (`Documents\PowerShell`,
  `Documents\WindowsPowerShell`, also under the Documents known folder when OneDrive
  moves it), Windows Terminal settings (packaged and unpackaged), and Git Bash's
  `~/.bashrc`, `~/.bash_profile`, `~/.bash_login`, `~/.bash_logout`, `~/.profile`,
  `~/.gitconfig`, `~/.config/git`.
- Network paths are classified from their text before anything opens them (even
  resolving `\\host\share` signs in to `host`, leaking an NTLM hash): `\\host\…`,
  `//host/…`, `\\?\UNC\…` and WebDAV `\\host@SSL\…` are network paths, `\\.\…`,
  `\\?\` before anything but a drive and `\??\…` are device paths, and
  `\\localhost\c$\…`, `\\127.0.0.1\…` or `\\<computer name>\…` are this computer
  through a share. Reading a network path asks under every preset and says it is one;
  writing or deleting one is refused, and so is every device path and loopback share
  (use the local path). The file tools refuse them before their first file access, an
  attachment on one is refused, and a mention of one is not checked for existence.
  Only drive paths and `\\?\C:\…` are canonicalized.
- The part of a path that does not exist yet is compared the way Win32 will create it:
  trailing dots and spaces dropped, `::$DATA` and `::$INDEX_ALLOCATION` dropped
  (`~\.claude.\settings.json` is `~\.claude\settings.json`). A named stream
  (`file.txt:x`) is refused for writing and asks for reading; a component that may be
  an 8.3 short name (`CLAUDE~1`) asks under every preset with no grant.
- Writes into a `.git` folder ask under every preset that may write, with no grant
  (`.git/config` can name a program for `core.fsmonitor`, `.git/hooks` holds programs,
  and git runs both). Asking rather than refusing keeps "set up a pre-commit hook"
  possible with the user's consent; the agent could reach the same files with
  `git config` anyway. The daemon's own git (`d1v-daemon/src/worktree.rs`) runs with
  `-c core.fsmonitor=false -c core.hooksPath=NUL` and `GIT_CONFIG_NOSYSTEM=1`.
- The Trash is `%USERPROFILE%\.d1v\Trash` (the Recycle Bin has no path to move into).
- There is no command sandbox on Windows (`available()` is false, as on Linux); see
  "No sandbox, so no grants" above.

### Threat notes

- Same-user processes are trusted as the user (as on macOS): they can read the
  daemon's files and start their own agent. What is defended is a lower-integrity or
  other-account process reaching the pipe, an elevated daemon driven by an ordinary
  process, a squatted stop event, and the agent itself turning one approval into
  lasting control (grants, start-up files, `.git`, the app's settings).
- Not defended: a squatted pipe name stops the daemon from starting (denial of
  service); repository filters (`filter.<name>.clean` with a `.gitattributes` the agent
  wrote) can still run during the daemon's `git status`, though writing `.git/config`
  asks; `git config core.fsmonitor …` through the shell under full access is not
  recognised; commands the user approves run unsandboxed with the user's rights.

### Chrome bridge

The native-messaging manifest is written to the browser's data folder and registered
under `HKCU\Software\Google\Chrome\NativeMessagingHosts\ai.d1v.chrome_bridge` (also
Chromium, Edge and Brave keys), whose default value is the manifest path. The launcher
is `chrome-bridge.cmd`. The bridge reaches the daemon through `d1v_core::ipc` like
every client.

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
