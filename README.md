<h1 align="center">d1v-cli</h1>

<p align="center">
  <a href="https://github.com/d1vai/d1v-cli/stargazers"><img src="https://img.shields.io/github/stars/d1vai/d1v-cli?style=flat&label=%E2%98%85&color=08C" alt="GitHub stars" /></a>
  <a href="https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml"><img src="https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/d1vai/d1v-cli/releases"><img src="https://img.shields.io/github/v/release/d1vai/d1v-cli?display_name=tag" alt="Release" /></a>
  <a href="https://crates.io/crates/d1v-cli"><img src="https://img.shields.io/crates/v/d1v-cli" alt="crates.io" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/d1vai/d1v-cli" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux-4493F8?style=flat" alt="macOS, Windows and Linux" />
  <a href="https://x.com/d1v_lab"><img src="https://img.shields.io/badge/X-000000?logo=x&logoColor=white" alt="Follow d1v on X" /></a>
  <a href="https://www.linkedin.com/company/d1v"><img src="https://img.shields.io/badge/LinkedIn-0A66C2?logo=linkedin&logoColor=white" alt="d1v on LinkedIn" /></a>
  <a href="#community"><img src="https://img.shields.io/badge/WeChat-07C160?logo=wechat&logoColor=white" alt="d1v WeChat group" /></a>
</p>

<p align="center">
  <sub><a href="README.md">English</a> · <a href="README.zh-Hans.md">简体中文</a></sub>
</p>

<h2 align="center">A local coding agent that keeps working after you close the window.</h2>

<p align="center">
  <code>d1vd</code> is an open-source coding-agent daemon in Rust. Sessions and their background
  tasks live in the daemon, not in a window, and survive a crash. Use your own API key, a local
  model, or the Codex and Claude Code you already have. The same <code>d1v</code> command deploys
  to <a href="https://www.d1v.ai">d1v.ai</a> when you want it to.
</p>

<h3 align="center"><a href="#start-in-three-steps"><ins>Get started</ins></a> &nbsp;·&nbsp; <a href="docs/headless.md"><ins>Headless mode</ins></a> &nbsp;·&nbsp; <a href="docs/commands.md"><ins>Command reference</ins></a></h3>

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
git diff | d1v agent run -p "Review this change" --provider agent:claude --model sonnet
```

## Features

- **Sessions outlive the window.** Close the app or the terminal and the agent keeps working.
  The desktop app, the CLI and the Chrome extension all connect to the same daemon, and a
  client that reconnects picks up where it left off.
- **Crash-safe history.** Every tool call is written down before it runs. After `kill -9`, the
  session is marked interrupted, its history is kept and nothing is replayed.
- **Bring your own model.** Any endpoint that speaks OpenAI Chat Completions, OpenAI Responses
  or Anthropic Messages, Ollama and LM Studio with no login, or an installed coding-agent CLI
  used as the model.
- **Light on your machine.** The agent itself adds little: about 15 MB of memory and 4k fixed
  tokens per request in [our benchmark](#performance). Your model's response time is still
  what you wait for.
- **MCP, rewind and headless runs.** MCP servers over stdio and Streamable HTTP, rewind that
  restores the files the session edited, and one-shot runs for scripts and CI.
- **Safe by default.** Nothing that needs approval runs without it. Writes to protected folders
  such as `~/.ssh` are refused under every permission mode, and deleted files go to the Trash.
- **No account needed.** The local agent works without a d1v.ai login.

## Supported models and agents

<p align="center">
  <kbd>Claude Code</kbd> &nbsp; <kbd>Codex</kbd> &nbsp; <kbd>GitHub Copilot</kbd> &nbsp; <kbd>OpenCode</kbd> &nbsp; <kbd>CodeBuddy</kbd> &nbsp;
  <kbd>Google Antigravity</kbd> &nbsp; <kbd>DeepSeek Harness</kbd> &nbsp; <kbd>MiniMax Code</kbd> &nbsp; <kbd>ZCode</kbd> &nbsp;
  <kbd>Ollama</kbd> &nbsp; <kbd>LM Studio</kbd> &nbsp; <kbd>vLLM</kbd> &nbsp; <kbd>+ any OpenAI or Anthropic compatible endpoint</kbd>
</p>

## Performance

These numbers are the agent's own overhead, not how fast you get an answer. Every agent
talked to the same scripted local model that replies at once, so model latency and answer
quality are left out. In real use the model's response, usually several seconds, is most of
the wait. The overhead matters for scripts that run many short prompts, for memory on a
laptop, and for resuming long sessions. Measured on one machine (Apple M4, 24 GB, macOS 27.2,
2026-12-22).

| Agent | Overhead per question, model time excluded | Peak memory | Tools | Fixed tokens per request |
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

With a real model the gap is much smaller. As an estimate (not measured), with a model that takes 3 s,
an answer arrives after about 3.0 s with d1vd, 3.25 s with Claude Code and 3.7 s with Codex.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/bench/agents-dark.svg">
  <img alt="Agent overhead per question (model time excluded), peak memory, fixed request size and long-session resume for d1vd, Claude Code, Codex, pi, OpenCode and CodeBuddy" src="docs/bench/agents-light.svg" width="100%">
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
   [Apple silicon](https://github.com/d1vai/d1v-app/releases/download/v2.0.4/D1V-AppleSilicon.dmg),
   [Intel Macs](https://github.com/d1vai/d1v-app/releases/download/v2.0.4/D1V-Intel.dmg) or
   [Windows](https://github.com/d1vai/d1v-app/releases/tag/windows-v2.0.1) (unsigned preview).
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

## Community

- **X:** follow [@d1v_lab](https://x.com/d1v_lab) for releases and updates.
- **LinkedIn:** [d1v](https://www.linkedin.com/company/d1v)
- **Pinterest:** [d1vlab](https://www.pinterest.com/d1vlab/)
- **WeChat:** scan to join the WeChat group or follow the official account. If the group is
  full or the code has expired, add our assistant on WeChat: `d1v_lab`.

<table>
  <tr>
    <td align="center"><img src="https://qr-shelf.agentic-soci-0677.chatgpt.site/img/231f2442-19e9-4b11-8477-943e229b5f40.png" alt="QR code for the d1v WeChat group" width="180" /><br /><sub>WeChat group</sub></td>
    <td align="center"><img src="https://qr-shelf.agentic-soci-0677.chatgpt.site/img/10a33537-82a3-4da6-ba87-be2787ebb03f.png" alt="QR code for the d1v WeChat official account" width="180" /><br /><sub>Official account</sub></td>
  </tr>
</table>

- **Bugs and ideas:** open an [issue](https://github.com/d1vai/d1v-cli/issues).
- **Show support:** a [star](https://github.com/d1vai/d1v-cli) helps other people find the project.

## Contributing

Pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test
and open one.

<a href="https://github.com/d1vai/d1v-cli/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=d1vai/d1v-cli" alt="Contributors to d1v-cli" />
</a>

## Star history

<a href="https://star-history.com/#d1vai/d1v-cli&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=d1vai/d1v-cli&type=Date&theme=dark" />
    <img alt="Star history chart for d1vai/d1v-cli" src="https://api.star-history.com/svg?repos=d1vai/d1v-cli&type=Date" width="100%" />
  </picture>
</a>

## Licence

[MIT](LICENSE)
