# Composer features: wire contract between d1vd and the D1V app

All changes are additive. `PROTOCOL_VERSION` stays 1. Unknown fields are ignored by both
sides. A client must treat `method_not_found` for any new RPC as "this daemon is older"
and hide the feature. A daemon that sends `methods` in its `hello` result lists every
method it answers (see "Handshake" in [ARCHITECTURE.md](ARCHITECTURE.md)), so the client
can hide a feature before trying it.

Errors use the usual codes: `invalid_params` (bad input, named file), `not_found`
(unknown session or command), `conflict` (wrong state: archived, mid-turn, nothing to
compact).

Types: `d1v-proto/src/composer.rs`. Handlers: `d1v-daemon/src/rpc.rs`,
`attachments.rs`, `files.rs`, `commands.rs`. Seeding of forks and side sessions:
`d1v-agent/src/fork.rs`. `session_read`: `d1v-agent/src/bus.rs`. Rewinds:
`d1v-agent/src/rewind.rs`; their files: `d1v-tools/src/restore.rs`, `d1v-daemon/src/restore.rs`.

## 1. `sessions.send` gains attachments and mentions

```jsonc
{
  "session_id": "ses_…", "text": "…", "delivery": "queue",
  "attachments": [                       // optional, at most 10
    {"path": "/abs/path/shot.png", "name": "shot.png", "mime": "image/png", "kind": "image"},
    {"path": "/abs/path/spec.pdf", "name": "spec.pdf", "mime": "application/pdf", "kind": "pdf"},
    {"path": "/abs/path/data.csv", "name": "data.csv", "kind": "file"}
  ],
  "mentions": [                          // optional
    {"kind": "file", "path": "src/parser.rs"},          // relative to the session cwd, or absolute
    {"kind": "session", "session_id": "ses_…", "title": "Helper"}
  ]
}
```

- The app and the daemon are on the same Mac: bytes never cross the socket, only paths.
  `path` must be absolute. `name` defaults to the file name; `mime` is optional.
- `kind: image | pdf`: at send time the daemon copies the file into
  `<home>/attachments/<session_id>/<first 16 hex digits of its sha256>.<ext>` (so a
  deleted temp file does not break history replay; identical bytes are stored once) and
  gives it to the model as a native image / document part of the user message in all
  three protocols (Chat Completions `image_url` / `file`, Anthropic `image` /
  `document` blocks, Responses `input_image` / `input_file`). Limits: 10 MB
  (10,485,760 bytes) per image or PDF; the type must be image/png, image/jpeg,
  image/gif, image/webp or application/pdf. The daemon checks the bytes themselves
  (magic numbers), not only `mime`: a `mime` outside that list, or bytes that are not
  such a file, fail. A violation fails the whole send with an `invalid_params` message
  naming the file, e.g. `invalid: attachment big.png: is 10485761 bytes; pictures and
  PDFs may be at most 10485760 bytes (10 MB)`. Nothing is queued or stored then.
- When the session's model cannot read pictures (or PDFs), the part is left out and the
  model reads a note in the text instead; this is decided per request, so switching to a
  model that can see them shows them again.
- `kind: file`: not copied and not inlined; it must exist. The model sees every
  attachment in an `<attached-files>` block (absolute path, size; pictures and PDFs are
  marked as attached below) and reads `file` ones with its own tools. A directory may be
  attached as `file`; it has no `size`.
- `mentions` do not change `text` (the text already contains `@src/parser.rs` or
  `@Helper`). At send time the daemon resolves each mention once (so what the model
  reads never changes and the provider's prompt cache stays valid) and appends a
  `<mentions>` block for the model: files with their resolved absolute path and whether
  they exist; sessions with id, title and state, plus one line saying it can read that
  session with `session_read` and message it with `session_send`.
- `text` may be empty when there is at least one attachment.

The `message` event gains the same data so clients can render it:

```jsonc
{"type": "message", "source": {"kind": "user"}, "text": "…",
 "attachments": [{"path": "<stored path for image/pdf, original path for file>", "name": "shot.png",
                  "mime": "image/png", "kind": "image", "size": 12345}],
 "mentions": [
   {"kind": "file", "path": "src/parser.rs", "resolved_path": "/abs/project/src/parser.rs", "exists": true},
   {"kind": "session", "session_id": "ses_…", "title": "Helper", "state": "idle"}
 ]}
```

Both fields are omitted when empty. Mentions come back as sent plus what the daemon
resolved: `resolved_path` and `exists` for files; for sessions `title` is the session's
title at send time and `state` its state then (both absent from `state` when no such
session exists, in which case the sent `title` is kept).

## 2. `files.search`

```jsonc
// params
{"cwd": "/abs/project", "query": "pars", "limit": 50}
// result
{"items": [{"path": "src/parse/", "kind": "dir"}, {"path": "src/parser.rs", "kind": "file"}], "truncated": false}
```

- Paths are relative to `cwd`, `/`-separated; a directory ends with `/`.
- Respects `.gitignore` (also in a folder that is not a git repository), `.ignore`,
  `.git/info/exclude` and the global git excludes, and skips `.git`. Hidden files are
  included. Fuzzy, case-insensitive, ranked best first: the query is a prefix of the file
  name; a substring of the name at a word start; a substring elsewhere in the name; its
  characters in order in the name; a substring of the whole path; its characters in order
  in the path. Within a tier: fewer skipped characters, then shorter paths, then
  alphabetical. An empty query returns the top-level entries (dirs first, then by name).
- A query ending in `/`, or whose part up to the last `/` names a directory in the index,
  lists (`src/`) or ranks (`src/pa`) inside that directory only.
- `truncated` is true when more entries matched than `limit`.
- The index (paths only) is cached per cwd in the daemon, at most 8 folders (least
  recently used dropped) and 500,000 entries per folder. The first query walks the
  folder; a query on an index older than 10 s answers from it at once and starts one
  background walk that replaces it. Measured on 50,500 entries (500 folders × 100
  files): warm query 1.2 ms in a release build, 28 ms in a debug build; cold walk 70 ms
  release. `limit` defaults to 50, max 200.
- Errors: `invalid_params` when `cwd` is not an absolute directory.

## 3. Custom slash commands

```jsonc
// commands.list params / result
{"cwd": "/abs/project"}
{"commands": [{"name": "review", "description": "Review the diff", "argument_hint": "[path]",
               "source": "project", "path": "/abs/project/.claude/commands/review.md"}]}
// commands.expand params / result
{"cwd": "/abs/project", "name": "review", "arguments": "src/"}
{"text": "…the prompt with $ARGUMENTS, $1, $2… substituted…"}
```

- Sources, later ones shadowed by earlier ones with the same name: `<cwd>/.d1v/commands/`,
  `<cwd>/.claude/commands/`, `<cwd>/.opencode/command/`, `~/.d1v/commands/`,
  `~/.claude/commands/`. `*.md`, recursive (4 levels; hidden folders skipped); a file in a
  subfolder is named `folder:name`. `source` is `project` or `user`. The list is sorted by
  name. `argument_hint` is omitted when absent.
- YAML-ish frontmatter (`---` lines): `description`, `argument-hint` (quotes stripped).
  Without a description, the first non-empty line of the body (leading `#` removed,
  trimmed to 80 chars).
- `$ARGUMENTS` is the whole argument string; `$1`…`$9` are whitespace-split (missing ones
  become empty). When the body has no placeholder and arguments were given, they are
  appended after a blank line. The expanded text is the body without frontmatter, trimmed.
- `name` may be given with or without the leading `/`; an unknown name is `not_found`.
- No shell execution of `!` lines; `@file` references stay as text.
- Built-in commands (below) live in the app and are not returned here.

## 4. `sessions.fork`

```jsonc
{"session_id": "ses_…", "title": "optional"}      // → SessionInfo of the new session
```

- A new top-level session in the same cwd with the same provider/model/effort/preset/
  engine whose history is the source's history up to now (what the model would see:
  after compaction). Forking a session that is mid-turn is allowed: it copies up to the
  last finished turn. The fork is idle; seeding does not start a turn.
- `SessionInfo` gains optional `forked_from: SessionId`, and optional `seeded_through:
  u64`: events with `seq <= seeded_through` in the new session are the copy of the
  source's history (clients may fold them away). The system note follows it.
- The fork's first model request carries a system note (a `message` event with
  `source: {"kind": "system"}` at `seeded_through + 1`): it was forked from
  `<id> "<title>"` and can message it with `session_send`.
- Default title: `<source title> (fork)` with `title_source: "auto"` (no title turn); a
  source that still has its placeholder title gives a placeholder fork that gets a
  generated title on its first message; a given `title` is the user's.
- Subagent sessions cannot be forked (`invalid_params`).
- Events a rewind undid (section 10) are not copied, nor the `rewound` events; with
  `through_seq`, rewinds after that point do not count.

How the history is copied: the source's main-agent events are copied into the new log
(not rendered into a text snapshot), so the fork's history is built by the same code as
any session's and provider replay stays valid: reasoning blocks (Anthropic thinking
signatures, Responses reasoning items) go back verbatim, every tool call stays paired
with its result, attachments keep their stored paths (under the source's attachments
folder). A compacted source contributes one `compacted` event with its latest summary
(`through_seq: 0`) followed by the events the summary did not replace. An unfinished
turn, and the messages it took, are left out. Subagents' own events are not copied
(their results are in the main agent's events).

## 5. Side questions (`/btw`): `sessions.side`

```jsonc
{"session_id": "ses_…", "text": "why did we pick sqlite?"}    // → SessionInfo of the side session
```

- Creates a session with `side_of: <session_id>` (new optional `SessionInfo` field),
  seeded with the parent's context as in fork (`seeded_through` set the same way), preset
  forced to `read_only`, no subagent and no session-bus tools (`sessions_list`,
  `session_send`, `session_read`), only read-only client tools, and runs the question as
  its first turn (a `user` message after the seed and the system note). The parent's log
  is not touched by creating a side chat.
- For example, ask in the side pane, “Send the hover countdown requirement to the main
  session.” The side agent can call `send_to_parent({"message":"Show time until quota reset on hover."})`.
  The local user must approve that exact text once. The daemon derives the destination
  from `side_of`. It sends only the approved text with the side session ID and a generic
  “Side Chat” title, using the existing session inbox. Idle parents start a turn,
  busy parents finish their current turn first, and interrupted parents wait for resume.
  The message carries session provenance and grants no additional permissions.
- Follow-ups go through plain `sessions.send` to the side session.
- Side sessions are excluded from the agent tools `sessions_list` and `session_read`, and
  are archived when their parent is archived. `sessions.list` returns them (clients
  filter on `side_of`).
- A side session does not get an automatic title turn; its title is the question on one
  line, trimmed to 60 chars (`title_source: "auto"`).
- Asking while the parent is mid-turn is allowed (context = up to the last finished turn).
- Errors: empty `text` (`invalid_params`), archived parent (`conflict`), a parent that is
  itself a side or subagent session (`invalid_params`).

## 6. Linked subtask: `sessions.create` gains `report_to`

```jsonc
{"cwd": "…", "title": "…", "report_to": "ses_parent", /* existing fields */}
```

- The new session's log starts with a system note (a `message` event with
  `source: {"kind": "system"}`, seq 1), so its first model request carries it: it was
  started by session `<id> "<title>"` as a subtask and should send its result there with
  `session_send` when done.
- The daemon registers a one-shot idle subscription for `report_to` on the new session
  (same as `notify_when_idle`), so the parent gets `<session-idle …>` when the subtask's
  first turn ends even if it never reports. Like every idle subscription it lives in
  memory and does not survive a daemon restart.
- `SessionInfo` gains optional `report_to: SessionId`.
- Errors: unknown `report_to` (`not_found`), archived (`conflict`).

## 7. `sessions.compact`

```jsonc
{"session_id": "ses_…"}     // → {}
```

Compacts now using the existing compaction (large tool results pruned, the head of the
conversation summarised with the session's model; the newest exchange is kept verbatim)
and appends a `compacted` event. Errors (`conflict`) when the session is mid-turn, is
archived, or has nothing to compact (empty or too short for a summary to be smaller).
While it runs, messages sent to the session wait and start a turn when it is done;
`sessions.interrupt` stops it.

## 8. Agent tool `session_read`

`session_read {id, last?}` for main agents (same availability as `session_send`): the
last `last` (default 20, max 50) user/assistant text messages of another session (user
messages, messages from other sessions, and assistant text; no tool calls, system
notices or subagents), each trimmed to 4,000 chars, total capped at 16,000 chars (newest
kept), oldest first, after a header with the session's id, title, state and folder. Not
for side sessions, subagent sessions or the caller itself.

## 9. Pending messages: `inbox.list`, `inbox.cancel`, `inbox.promote`, `inbox.changed`

A message sent with `sessions.send` waits in the session's inbox until a turn takes it
(`steer` items before the running turn's next step, `queue` items when it ends; an idle
session takes everything at once). Clients can see, cancel and hurry those items.

```jsonc
// sessions.send result (was {}): the pending item the message became
{"inbox_id": "inb_…"}

// inbox.list params / result: oldest first
{"session_id": "ses_…"}
{"items": [{"id": "inb_…", "text": "…", "delivery": "queue", "source": {"kind": "user"},
            "created_at": 1765000000000,
            "attachments": [ /* as stored at send time, omitted when none */ ],
            "mentions": [ /* resolved at send time, omitted when none */ ]}]}

// inbox.cancel params / result: the removed item, so the client can put its text back
{"session_id": "ses_…", "id": "inb_…"}
{"id": "inb_…", "text": "…", "delivery": "queue", "source": {"kind": "user"}, "created_at": …}

// inbox.promote params / result: "Send now", the item with delivery "steer"
{"session_id": "ses_…", "id": "inb_…"}
{"id": "inb_…", "text": "…", "delivery": "steer", "source": {"kind": "user"}, "created_at": …}

// inbox.changed notification: the whole pending list after any change
{"session_id": "ses_…", "items": [ /* as in inbox.list */ ]}
```

- The list holds every source: the user's messages, the relay's (`remote_user`), other
  sessions' (`session`) and system notes (`system`, e.g. a finished background task).
  Clients usually show only `user` and `remote_user` items.
- `inbox.cancel` and a turn taking the item are one SQLite statement each on the single
  writer, so exactly one wins. A cancel that loses gets `not_found`: the message is already
  in the session (as a `message` event), too late to edit. The same holds for
  `inbox.promote`. Unknown sessions are `not_found` too; promoting into an archived
  session is `conflict`.
- `inbox.promote` changes the delivery in place (the item keeps its place in the order).
  A running turn takes it before its next model request; a turn whose model already
  gave its final answer ends and the item starts the next turn at once. On an idle
  session it starts a turn, as `sessions.send` does.
  For example, queue a screenshot with ⌘Return, then click **Send now**. Codex and
  Claude Code receive the picture, text and resolved mentions in the running turn.
  Agent slash commands still start their own turn.
- `inbox.changed` goes to the clients that get the session's events (subscribed to it,
  or to all sessions), after every push (`sessions.send`, `sessions.side`, `session_send`,
  idle notices, task notes), take, cancel and promote. When a turn takes items, their
  `message` events are sent first and `inbox.changed` right after, so a client never sees
  an item in neither place; a client that wants no moment with both can drop a pending
  row when its `message` event arrives (same text and source, event `at` not before the
  item's `created_at`). The daemon reads the list and queues the notification under one
  lock, so the last `inbox.changed` a client gets is always the current list. Old clients
  ignore the notification.
- No change to the store schema: the `inbox` table already had the columns.

## 10. Rewind: `sessions.rewind` and the `rewound` event

"Rewind" and in-place "Edit" of a user message: the conversation goes back to the state
right after an earlier event. The log stays append-only; nothing is deleted or renumbered.

```jsonc
// sessions.rewind params / result: the appended event
{"session_id": "ses_…", "through_seq": 41}
{"session_id": "ses_…", "seq": 57, "at": 1765000000000, "agent_path": ["main"],
 "type": "rewound", "through_seq": 41}
```

- Semantics: an event is in effect unless some later `rewound` event has a `through_seq`
  below its `seq`. So a rewind hides every event (of any agent path) with `seq` in
  `(through_seq, seq of the rewound event)`. Rewinds compose without looking at each
  other: a later rewind to an earlier point hides everything after that point, earlier
  rewinds included; a rewind to a point inside a range that is already hidden hides that
  range's successors too. To undo a user message and everything after it, rewind to the
  message's `seq - 1`. `rewound` events themselves are never "in effect".
- Clients: on a `rewound` event, drop everything shown for events after `through_seq`
  (and the state those events changed on earlier rows) and keep going; replaying the log
  from `seq` 1 gives the same result. Clients that do not know the kind ignore it, so
  they keep showing the undone part until they are updated.
- Daemon side (`d1v-agent/src/rewind.rs`): the model's history, forks and side
  questions (`sessions.fork`, also with `through_seq`), `session_read`, title
  generation, the crash repair and subagent follow-ups read the log through one
  filter. It is one forward pass: kept events form a list sorted by `seq`, a rewind is a
  binary-searched tail cut, so the cost does not depend on the number of rewinds.
  Compaction needs nothing special: a `compacted` event inside a rewound range is
  undone with it (the summary before it, if any, applies again); a compaction after a
  rewind summarises only what is in effect.
- When the point is inside a turn (a message sent while the turn ran) or while a
  subagent's call was open, the daemon appends, right after the `rewound` event, what
  closes what the rewind left open: `approval_resolved` (`cancelled`), `tool_result`
  (`interrupted`), `turn_finished` (`interrupted`). Things that were already open before
  (a turn the daemon died in) are left alone.
- Titles: a rewind to before the first user message turns an `auto` title back into
  `placeholder` (the text stays) so the next first message names the session again; a
  title the user set is kept.
- Errors: unknown session `not_found`; a side question or subagent session
  `invalid_params`; `through_seq` at or past the end of the log, or nothing after it
  still in effect `invalid_params`; archived, running, waiting for an approval, mid
  compaction, or a subagent of the session still working `conflict`. The check and the
  append hold the session's runner slot, so no turn starts in between; a message sent
  meanwhile starts its turn right after. Pending inbox items are left as they are.
- Without `restore` (or with `"conversation"`) files are not touched.

### Files: `restore`, `sessions.rewind_preview` and `files_restored`

```jsonc
// sessions.rewind params: `restore` is "conversation" (default), "files" or "both"
{"session_id": "ses_…", "through_seq": 41, "restore": "both"}
// result: the first event appended (`rewound`, or `files_restored` for "files") plus `files`
{"session_id": "ses_…", "seq": 57, …, "type": "rewound", "through_seq": 41, "files": { /* report */ }}

// sessions.rewind_preview params / result; writes nothing
{"session_id": "ses_…", "through_seq": 41}
{"through_seq": 41, "conversation": true, "files": {
  "files": [{"path": "/repo/a.rs", "action": "restore"}],      // restore | delete | recreate
  "skipped": [{"path": "/repo/b.rs", "reason": "changed_since"}],
  "shell_commands": 2, "background_tasks": 0, "other_tools": 0}}

// the event a restore appends
{…, "type": "files_restored", "restore_id": "…", "through_seq": 41, "conversation": true, "report": { }}
```

- Only the user can start it: it is an RPC, not a tool. A daemon without
  `sessions.rewind_preview` answers `method_not_found` and ignores `restore`, so a client
  must not offer files before a preview has answered.
- What is restored: files this session (its subagents included) changed with `edit`,
  `write` or `apply_patch` after the point, as the file journal has them. The state at the
  point is the content before the first change after it. Files have one history in real
  time: a change counts even when a rewind has since hidden the turn that made it.
- What is not: changes by shell commands, background tasks and other tools (MCP) have no
  record. The report counts how many of them ran after the point. Files that sessions
  linked to this one changed belong to those sessions.
- A file is left alone and listed in `skipped` when its content is not what this session
  last wrote (`changed_since`), when something else changed it between the session's edits
  (`changed_between`), when a stored content is missing or damaged (`content_missing`),
  when it is outside the session's folder (`outside_root`), behind a symbolic link
  (`symlink`), not a regular file (`not_a_file`), being changed by another session
  (`in_use`), or when reading or writing it failed (`failed`, with `message`). A file that
  is already as it was is not listed.
- A point inside a turn: the journal keeps one entry per turn and path. A file the turn
  changed only after the point is restored, one it changed only before is not touched, one
  it changed on both sides (or where that is unknown) is skipped as `split_turn`.
- Created files go to the Trash. A deleted file is written again with the permission bits
  it had (0644 when they were not recorded); any other file keeps its current bits.
  Folders the session created stay.
- Order: the plan is stored, then each file is checked again, journaled and written
  atomically, then the events are appended in one transaction and the plan is removed. A
  daemon that died in between finishes the plan when it starts, before any turn. If the
  log has grown past the plan, the conversation part is dropped, so no newer message is
  hidden.
- A restore is journaled like any change. To undo one, rewind `files` to the `seq` of its
  `files_restored` event minus 1.
- `"files"` with nothing to restore is `invalid_params`; `"both"` then rewinds the
  conversation only and appends `files_restored` just when files were skipped. All refusals above apply.
- The model is told, by a system note in its history, when files no longer match the
  conversation it sees.

## Built-in slash commands (app side, for reference)

`/btw <question>`, `/fork`, `/subtask <prompt>`, `/new`, `/compact`, `/model`, `/effort`,
`/mode`, `/tasks`, `/changes`, `/terminal`, `/rename <title>`, `/copy`, `/export`,
`/interrupt`, `/archive`.
