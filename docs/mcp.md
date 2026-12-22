# MCP servers

Agents of the local daemon (`d1vd`) can use the tools of
[MCP](https://modelcontextprotocol.io) servers: programs on this computer (stdio) and
servers with a Streamable HTTP address.

```bash
# A program. Everything after `--` is the command.
d1v agent mcp add files -- npx -y @modelcontextprotocol/server-filesystem ~/Documents

# An HTTP server. Quote ${...} so that your shell leaves it alone.
d1v agent mcp add tracker --url https://mcp.example.com/mcp \
  --header 'Authorization: Bearer ${TRACKER_TOKEN}'

d1v agent mcp list
```

## Configuration

Your own servers apply to every project. They are in `mcp.json` in the daemon's folder,
readable by you only: `~/Library/Application Support/ai.d1v/local` on macOS,
`%LOCALAPPDATA%\ai.d1v\local` on Windows, `~/.d1v/local` on Linux, or
`$D1V_LOCAL_HOME`. A project can bring its own in
`.mcp.json`; the nearest one from the session's folder up to the top of the repository
counts. Both files have the same shape:

```json
{
  "mcpServers": {
    "files": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/data"],
      "env": { "LOG_LEVEL": "info" }
    },
    "tracker": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${TRACKER_TOKEN}" },
      "timeout": 60000
    }
  }
}
```

| Field | Meaning |
|---|---|
| `type` | `stdio` or `http` (also `streamable-http`). May be left out: `command` means stdio, `url` means HTTP |
| `command`, `args`, `env` | The program. No shell reads the arguments |
| `url`, `headers` | The HTTP address and headers sent with every request to it |
| `timeout` | Longest tool call in milliseconds (default 5 minutes, at most 1 hour) |
| `disabled` | `true` switches the server off |

Changes count from the next turn. When both files define a name, yours is used and the
project's is listed as `shadowed`.

### Variables and secrets

`${NAME}` and `${NAME:-default}` are replaced in `command`, `args`, `env`, `url` and
`headers` with the **daemon's** environment variables. A daemon started by the D1V app
does not have what your shell profile exports. A variable that is not set is an error;
the server does not start.

Prefer `${NAME}` to a key written into the file. Values from variables, and values whose
name looks like a key, token or password, are replaced with `***` in lists, approval
questions, errors, tool results and the server's log. This is a safety net: a secret the
server sends back in another form is not recognised.

A program does not inherit the daemon's environment, only basics such as `PATH`, `HOME`
and proxy settings, and what `env` gives it. On macOS and Linux it is started through
your login shell, whose profile can add variables of its own.

## A project's servers need your approval

`.mcp.json` comes with the repository, so anyone who can change the repository can change
it. Nothing in it is started or contacted until you approved that definition for that
project. The question appears at the start of a turn, under every permission preset, full
access included. You can also answer it ahead of time:

```bash
d1v agent mcp approve tracker   # shows the definition, then asks
d1v agent mcp revoke tracker
```

- Any change of the definition (command, an argument, a variable, the address, …) asks again.
- "No" counts for the session. "Yes" is kept in `mcp-state.json` in the daemon's folder.
- If nobody can be asked, the server stays off.
- An approval covers the definition, not the program behind it: a script in the
  repository can change without the definition changing.
- Worktrees that the daemon makes for sessions share the approvals of their repository.

**Programs run outside the sandbox**, with your rights, like anything you start in a
terminal. Approve only what you would run yourself.

## Tools and permissions

A tool is called `mcp__<server>__<tool>`. Characters that model providers do not take
become `_`; names that are too long, or would be the same, end in a short hash.

Tools do not make the prompt longer: agents see the server's name and number of tools and
look up the rest with `more_tools`.

Every call passes the same gate as the built-in tools:

| Preset | MCP tool |
|---|---|
| Read only | Refused; servers are not started |
| Ask, Accept edits | Asks. "Always allow" is for that tool of that definition |
| Full access | Runs |

What a server says about its tools, such as `readOnlyHint`, changes nothing. Its
descriptions and results are data, and its `instructions` are not used. Results are cut to
the size limit of all tools. Of several pictures in a result the first is shown.

## Running servers

Each session has its own connection to each server it uses. It starts when a turn needs to
know the server's tools for the first time, or when one is called, and ends when the
session is archived or the daemon stops. It is listed among the background tasks
(`d1v daemon tasks`); the log of a program is what it writes to stderr.

- A start may take 60 seconds; a turn waits 10 seconds for it and gets the tools later.
- A server that stops is started again at the next call, at most 3 times a minute. The
  call it was working on is reported as failed and **not** repeated.
- A server that does not start is left alone for 5 minutes, or until `enable` or a changed
  definition.
- Stopping a turn, or a timeout, cancels the call at the server.

## Commands

All accept `--format json`. The daemon must be running. Except for `list`, an agent that
runs them from its shell is refused.

| Command | |
|---|---|
| `d1v agent mcp list [--cwd DIR]` | Servers with state and tools. Starts nothing |
| `d1v agent mcp add NAME [--env N=V]… [--timeout MS] [--replace] -- COMMAND [ARG]…` | Add a program |
| `d1v agent mcp add NAME --url URL [--header 'N: V']… [--timeout MS] [--replace]` | Add an HTTP server |
| `d1v agent mcp remove NAME` | Remove one of your own |
| `d1v agent mcp enable\|disable NAME [--project [--cwd DIR]]` | Switch one of your own, or the project's |
| `d1v agent mcp approve NAME [--cwd DIR] [--yes]` | Allow the project's definition |
| `d1v agent mcp revoke NAME [--cwd DIR]` | Take that back |

States: `pending_approval`, `disabled`, `shadowed`, `invalid`, `idle` (starts when
needed), `starting`, `running`, `failed`.

## Requests of the daemon

Additive to protocol 1; types in `d1v-proto/src/mcp.rs`.

| Method | Params |
|---|---|
| `mcp.list` | `{cwd?, session_id?}` → `{servers, errors?}` |
| `mcp.add` | `{name, definition, replace?}` |
| `mcp.remove` | `{name}` |
| `mcp.set_enabled` | `{name, enabled, cwd?}`; `cwd` means the project's server |
| `mcp.approve` | `{name, cwd, fingerprint}`; the fingerprint `mcp.list` gave with the definition the user saw |
| `mcp.revoke` | `{name, cwd}` |

`mcp.add`, `mcp.set_enabled` and `mcp.approve` are refused for remote clients (the relay).
The question about a project's server is an ordinary `approval_requested` event with
`approval.tool = "mcp"`, an empty `call_id` and `local_only`.

## Protocol support

Revision 2026-07-28, and the `initialize` handshake of 2025-11-25, 2025-06-18, 2025-03-26
and 2024-11-05, found out by asking the server. Supported: tools (with pagination and
change notifications), ping, cancellation, JSON and event-stream answers, HTTP sessions
and resumed streams.

Not supported:

- **OAuth.** A server that needs it answers 401 and is shown as `failed`. Use a header
  with a token if the server takes one.
- The older HTTP+SSE transport (`"type": "sse"`).
- Resources, prompts, sampling, elicitation, roots, tasks.
- HTTP redirects: only the address in the definition is contacted.
