<div align="center">

# d1v-cli

**A coding-agent daemon in Rust: 20 ms to answer, 4 MB at idle, any model.**

Sessions keep running after you close the window and survive a crash. Bring your own API
key, a local model, or the Codex and Claude Code you already use.

[![CI](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml/badge.svg)](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml)
[![Release](https://img.shields.io/github/v/release/d1vai/d1v-cli?display_name=tag)](https://github.com/d1vai/d1v-cli/releases)
[![crates.io](https://img.shields.io/crates/v/d1v-cli)](https://crates.io/crates/d1v-cli)
[![License](https://img.shields.io/github/license/d1vai/d1v-cli)](LICENSE)

**[English](README.md)** | **[简体中文](README.zh-Hans.md)**

[Performance](#performance) · [Start](#start-in-three-steps) · [Headless](docs/headless.md) · [Local models](#ollama-and-lm-studio-no-login) · [MCP](docs/mcp.md) · [Design](#design) · [Command reference](docs/commands.md)

</div>

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
git diff | d1v agent run -p "Review this change" --provider agent:claude --model sonnet
```

- **Small and fast.** 20 ms to answer and 14–17 MB of memory, against 247 ms and about
  130 MB for Claude Code, on the same machine with the same scripted model
  ([method](#performance)).
- **Outlives the window.** Close the app or the terminal and the session and its background
  tasks keep running in `d1vd`. After `kill -9`, the history is kept and unfinished tool
  calls are marked interrupted, not replayed.
- **Any model.** Endpoints that speak OpenAI Chat Completions, OpenAI Responses or
  Anthropic Messages; Ollama and LM Studio with no login; or an installed Codex,
  Claude Code, Copilot or OpenCode CLI used as the model.
- **The parts you expect.** MCP servers over stdio and Streamable HTTP, rewind that
  restores files, and headless runs for scripts and CI.
- **No account needed.** The local agent works without a d1v.ai login. The same `d1v`
  command deploys to [d1v.ai](https://www.d1v.ai) when you want it to.

The daemon runs on macOS, Windows and Linux. The
[D1V desktop app](https://github.com/d1vai/d1vai_app) for Mac and Windows is its graphical
client and ships with the daemon inside.

## Performance

Measured on one machine (Apple M4, 24 GB, macOS 27.2, 2026-12-22). Every agent talked to
the same scripted local model, so the numbers show the agent's own overhead, not model
latency and not answer quality.

| Agent | Answer one question | Peak memory | Tools | Fixed tokens per request |
|---|---:|---:|---:|---:|
| **d1vd 0.1.55** | **20 ms** (2 ms when the daemon is already running) | **14–17 MB** | 11 | ~4.0k |
| Claude Code 2.1.353 | 247 ms | 124–135 MB | 12 | ~12.7k |
| Codex 0.167.0 | 698 ms | 126–134 MB | 10 | ~9.6k |
| OpenCode 2.5.1 | 972 ms | 437–439 MB | 12 | ~5.2k |
| pi 0.79.10 | 733 ms* | 179–185 MB | 4 | ~1.4k |
| CodeBuddy 2.191.3 | 2.7 s | 607 MB | 23 | ~25.8k |

"Fixed tokens" is the system prompt plus tool definitions sent with every request,
estimated as bytes / 4. CodeBuddy is the CLI that WorkBuddy is built on.
\* pi's figure is from an earlier, quieter run the same day; the recorded run gave 2.6 s.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/bench/agents-dark.svg">
  <img alt="Time to answer one question, peak memory, fixed request size and long-session resume for d1vd, Claude Code, Codex, pi, OpenCode and CodeBuddy" src="docs/bench/agents-light.svg" width="100%">
</picture>

- **Idle:** 4.0 MB of memory and 0.00% CPU over 120 s. Ten sessions with 20 background
  tasks add 5.9 MB in the daemon; the tasks' own processes are extra.
- **Resuming a 50,000-event session:** `d1vd` reaches the first model request in 174 ms at
  155 MB. Claude Code takes 1.0 s and 249 MB, Codex 1.0 s and 259 MB, pi 1.1 s and 395 MB.
  Their times include process start; `d1vd` was already running.
- **Crash:** after `kill -9` in the middle of a tool call, the session is marked
  interrupted, its history is kept and the task is reclaimed. Only `d1vd` was put through
  this test.

Method, scripts and raw numbers: [bench/RESULTS.md](bench/RESULTS.md). Task completion
(Terminal-Bench) is not measured yet.

## Start in three steps

1. **Install the app.** Download D1V for
   [Apple silicon](https://github.com/d1vai/d1vai_app/releases/download/v2.0.3/D1V-AppleSilicon.dmg),
   [Intel Macs](https://github.com/d1vai/d1vai_app/releases/download/v2.0.3/D1V-Intel.dmg) or
   [Windows](https://github.com/d1vai/d1vai_app/releases/tag/windows-v2.0.1) (unsigned preview).
2. **Choose a model.** Pick "Use Local Workbench Without an Account", then add a provider
   in Settings > Model Providers: your own API key, or a local server.
3. **Start a session.** Choose a folder and send the first message. You can close the app
   while the agent works; the session keeps running in the daemon.

### From a terminal

The `d1v` command contains the same daemon. On macOS and Linux:

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
d1v daemon run       # runs in the foreground; the app starts its own
d1v daemon status    # sessions and running tasks
```

On Windows, take the zip from [Releases](https://github.com/d1vai/d1v-cli/releases).
[Other ways to install](docs/commands.md#install) include Homebrew and Cargo.

Headless mode runs one prompt and exits, for scripts and CI. `--format` takes `text`,
`json` or `stream-json`. Nobody is there to approve anything, so an action that needs
approval is denied; `--permission-mode` sets what the agent may do. See
[docs/headless.md](docs/headless.md).

```sh
git diff | d1v agent run -p "Review this change" --format json
```

### Deploy to d1v.ai

Deploying needs a d1v.ai account. The local agent does not.

```sh
d1v auth login --browser
d1v --preview
d1v --prod
```

The CLI also manages projects, environment variables, databases, cron jobs and cloud
containers. Everything is in the [command reference](docs/commands.md).

## Ollama and LM Studio, no login

Local servers need neither a d1v.ai account nor an API key. In the app, open
Settings > Model Providers and click **Ollama** or **LM Studio**; the address is filled in.

| Server | Address |
|---|---|
| Ollama | `http://localhost:11434/v1` |
| LM Studio | `http://localhost:1234/v1` |
| vLLM or another OpenAI-compatible server on your network | `http://<host>:<port>/v1` |

Without the app, write `providers.json` in the daemon's data folder. The daemon then asks
the server for its model list:

```json
{
  "default": "ollama",
  "profiles": [
    { "id": "ollama", "name": "Ollama", "base_url": "http://localhost:11434/v1" }
  ]
}
```

The folder is `~/Library/Application Support/ai.d1v/local` on macOS,
`%LOCALAPPDATA%\ai.d1v\local` on Windows and `~/.d1v/local` on Linux. Set `D1V_LOCAL_HOME`
to use another one.

## Design

### Principles

- **The daemon outlives the window.** Sessions and background tasks keep running after the
  app quits. A client that reconnects picks up at the event where it left off.
- **One task model.** Everything that keeps running is started by the task supervisor,
  which records the session, turn and subagent it came from. One page can therefore list
  every background task, and stopping a task stops the processes it started.
- **Log before effect.** A tool call is written to the store before it runs. After a crash,
  unfinished calls are marked interrupted and nothing is replayed.
- **Fail closed.** If no one is there to approve a tool call that needs approval, it does
  not run. Messages from other sessions, tool output, files and web pages cannot grant
  permission.
- **Bounded and paged.** Event queues have limits, task output is read from the tail and
  history by page.
- **Lean requests.** The fixed prompt and tool list stay near 4k tokens. Rarely used
  session and task tools are sent only after the model asks for them through `more_tools`.
- **Crates meet through contracts.** The agent loop, tools, task supervisor and store do
  not depend on each other. They share traits in `d1v-core` and wire types in `d1v-proto`.

On macOS, shell commands run in a Seatbelt sandbox that limits where they can write, except
under full access. Windows and Linux have no such sandbox; on Windows each shell command
asks for approval unless the session has full access.

### Extending the agent

Today the agent reads instructions from `AGENTS.md` and `CLAUDE.md`, and custom slash
commands from Markdown files in `.d1v/commands/` and `.claude/commands/`. It can use your
own Chrome through the [D1V extension](d1v-chrome/README.md).

The agent can use tools from MCP servers, over stdio or Streamable HTTP. A server that a
repository's `.mcp.json` defines starts only after you approve that definition. OAuth is not
supported yet. See [docs/mcp.md](docs/mcp.md).

```sh
d1v agent mcp add files -- npx -y @modelcontextprotocol/server-filesystem ~/Documents
```

Rewind takes a session back to an earlier message and restores the conversation, the files
or both. It covers files the session changed with its edit tools. A file something else has
changed since is left alone and reported, and changes made by shell commands are not undone.

Hooks and native loading of skills are planned and not built yet.

### Architecture

```mermaid
flowchart TB
  app["D1V app<br/>macOS, Windows"] --> daemon
  cli["d1v CLI"] --> daemon
  chrome["Chrome extension<br/>d1v-chrome"] --> daemon
  daemon["d1vd: server, approvals, session runner<br/>d1v-daemon"]
  daemon --> agent["Agent loop<br/>d1v-agent"]
  daemon --> tools["Tools and permissions<br/>d1v-tools"]
  daemon --> tasks["Task supervisor<br/>d1v-tasks"]
  daemon --> store["SQLite store<br/>d1v-store"]
  agent --> contracts["Shared contracts<br/>d1v-core, d1v-proto"]
  tools --> contracts
  tasks --> contracts
  store --> contracts
  agent --> models["Model endpoint"]
  cli --> cloud["d1v.ai"]
```

This is one Rust workspace. Clients talk to the daemon in JSON-RPC 2.0 over a Unix socket,
or a named pipe on Windows. The crate-by-crate contract is in
[docs/local-daemon/ARCHITECTURE.md](docs/local-daemon/ARCHITECTURE.md).

## Contributing

You need Rust 1.95 or later. Run `cargo fmt --all` and `cargo test --workspace` before you
open a pull request, and read [AGENTS.md](AGENTS.md) for the working rules. Build and
debugging notes are in the [command reference](docs/commands.md#development). Report bugs in
[Issues](https://github.com/d1vai/d1v-cli/issues).

## Licence

[MIT](LICENSE)
