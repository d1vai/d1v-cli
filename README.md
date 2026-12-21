<div align="center">

# D1V CLI

Deploy, inspect, and work inside D1V projects from your terminal.

[![CI](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml/badge.svg)](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml)
[![Release](https://img.shields.io/github/v/release/d1vai/d1v-cli?display_name=tag)](https://github.com/d1vai/d1v-cli/releases)
[![crates.io](https://img.shields.io/crates/v/d1v-cli)](https://crates.io/crates/d1v-cli)
[![Homebrew](https://img.shields.io/homebrew/v/d1v?tap=d1vai%2Ftap)](https://github.com/d1vai/homebrew-tap)
[![License](https://img.shields.io/github/license/d1vai/d1v-cli)](LICENSE)
[![Stars](https://img.shields.io/github/stars/d1vai/d1v-cli)](https://github.com/d1vai/d1v-cli/stargazers)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange)](https://www.rust-lang.org/)

Project-aware by default. Works with Codex and Claude Code. Supports cloud and local runtimes.

<samp>

**[English](README.md)** ┃ **[简体中文](README.zh-Hans.md)**

</samp>

</div>

## Quick Start

Install, authenticate, and deploy the current directory:

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
d1v auth login --browser
d1v --preview   # or: d1v --prev
d1v --prod
```

The CLI reads `D1V_PROJECT_ID` from the current directory's `.env` first, then
from the process environment and `.d1v/project.json`. Explicit project
arguments always win. When no project can be resolved interactively, choose one
from the project picker. Cloud environment variables are merged into `.env`;
local values are kept by default when keys conflict.

Run `d1v --help` for the complete command list.

## Coding Agent Skill

The official, versioned d1v Skill lives at
[`skills/d1v/SKILL.md`](skills/d1v/SKILL.md). It gives Codex and Claude Code
safe instructions for project workspaces, container commands, preview
deployments, and user-confirmed production releases.

The curl installer uses `--install-skill auto` by default. It installs only
for Codex and Claude Code executables already available on `PATH`; it does not
install either coding agent and succeeds without changes when neither is found.
Use the same behavior manually:

```sh
d1v skill install --agent auto
```

Use `--agent codex`, `--agent claude`, or `--agent all` to explicitly choose
targets. Skills are written below `${CODEX_HOME:-~/.codex}/skills/d1v` and
`${CLAUDE_CONFIG_DIR:-~/.claude}/skills/d1v`. An identical Skill is left alone;
a different existing `SKILL.md` is backed up beside it as
`SKILL.md.d1v-backup-<UTC timestamp>` before replacement. The legacy
`https://www.d1v.ai/cli-skill.md` URL remains available and redirects to this
canonical file.

## Architecture

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/architecture-dark.svg">
  <img alt="d1v-cli architecture: clients talk to the d1vd daemon over a Unix socket; inside it the server, agent loop, tools, task supervisor and store meet through shared contracts" src="docs/architecture-light.svg" width="100%">
</picture>

`d1v-cli` is one Rust workspace. The `d1v` command talks to the d1v.ai cloud. The
local daemon, `d1vd`, runs coding-agent sessions on your Mac for the D1V app, the
CLI and the Chrome extension. Clients connect over a Unix socket with JSON-RPC 2.0.
Every event has a sequence number, so a client that reconnects picks up where it
left off. The crate-by-crate contract is in
[docs/local-daemon/ARCHITECTURE.md](docs/local-daemon/ARCHITECTURE.md).

### Design principles

- **The daemon outlives the window.** Sessions and background tasks keep running
  after the app quits, and the web or iPhone app can watch and take over. When
  there is nothing to do, the daemon uses 4 MB and no CPU.
- **One task model.** Everything that keeps running is a task started by the task
  supervisor, which records where it came from (session, turn, subagent). No tool
  starts a process on its own. That is why one page can list every background task
  across all sessions, and why stopping a session leaves no orphan processes.
- **Log before effect.** A tool call is written to the store before it runs. After a
  crash, unfinished calls are marked interrupted, the session's history is kept and
  nothing is replayed by surprise.
- **Fail closed.** If no one is there to approve a tool call, it does not run. Only
  the user can grant permission. Messages from other sessions, tool output, files
  and web pages are data. Deleted files go to the Trash, and undo touches only what
  the session itself changed.
- **Small, bounded and paged.** Event queues have limits, task output is read by
  tail and history by page, so a 50,000-event session resumes in under 0.2 s.
- **Every request is lean.** The fixed prompt and tool list stay near 4k tokens.
  Rarely used tools are fetched only when a model asks for them through
  `more_tools`.
- **Crates meet through contracts.** The agent loop, tools, task supervisor and store
  never depend on each other. They share traits in `d1v-core` and wire types in
  `d1v-proto`, and the daemon puts them together. Each part can be tested alone.
- **Few ways to extend.** Extensions come through MCP, skills and hooks; there is no
  plugin marketplace.

## Performance

D1V's local agent, `d1vd`, is a Rust daemon. It was measured beside other coding
agents on one machine (Apple M4, 24 GB, macOS 27.2, 2026-12-22). Each agent
talked to the same scripted local model, so the numbers show the agent's own
overhead, not model latency and not answer quality.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/bench/agents-dark.svg">
  <img alt="Time to answer one question, peak memory, fixed request size and long-session resume for d1vd, Claude Code, Codex, pi, OpenCode and CodeBuddy" src="docs/bench/agents-light.svg" width="100%">
</picture>

| Agent | Answer one question | Peak memory | Tools | Fixed tokens per request |
|---|---:|---:|---:|---:|
| **d1vd 0.1.55** | **20 ms** (2 ms when the daemon is already running) | **14–17 MB** | 11 | ~4.0k |
| Claude Code 2.1.353 | 247 ms | 124–135 MB | 12 | ~12.7k |
| Codex 0.167.0 | 698 ms | 126–134 MB | 10 | ~9.6k |
| OpenCode 2.5.1 | 972 ms | 437–439 MB | 12 | ~5.2k |
| pi 0.79.10 | 733 ms | 179–185 MB | 4 | ~1.4k |
| CodeBuddy 2.191.3 | 2.7 s | 607 MB | 23 | ~25.8k |

"Fixed tokens" is the system prompt plus tool definitions that each agent sends
with every request, estimated as bytes / 4. `d1vd` keeps rarely used session and
task tools behind a small `more_tools` lookup, so they cost nothing until a model
asks for them. CodeBuddy is the CLI that WorkBuddy is built on. pi's time ranged
from 0.7 s on a quiet machine to 2.6 s on a busy one.

Other results from the same run:

- Idle daemon: 4.0 MB memory, 0.00% CPU over 120 s. Ten sessions with 20
  background tasks add 5.9 MB.
- Resuming a 50,000-event session: `d1vd` reaches the first model request in
  174 ms at 155 MB. Claude Code takes 1.0 s and 249 MB, Codex 1.0 s and 259 MB,
  and pi 1.1 s and 395 MB. Their times include process start.
- Stopping a command that started a child process: only pi left an orphan
  process behind.
- `d1vd` survives `kill -9` in the middle of a tool call: the session is marked
  interrupted, its history is kept and the task is reclaimed. It also refuses a
  second session that tries to write a file another session holds.

The scripts, method and raw numbers are in [bench/RESULTS.md](bench/RESULTS.md).
Re-run them with `python3 bench/agents/run.py` and redraw the charts with
`python3 bench/charts/make_charts.py`.

## D1V Mobile App

Pair the terminal workflow with [`d1vai_app`](https://github.com/d1vai/d1vai_app),
the official open-source Flutter client for d1v.ai. Use the CLI for fast local
and CI workflows, and the mobile app to create projects, continue AI sessions,
inspect files, monitor deployments, and manage your workspace away from a desk.

[![d1vai_app Stars](https://img.shields.io/github/stars/d1vai/d1vai_app?label=d1vai_app%20stars)](https://github.com/d1vai/d1vai_app/stargazers)
[![Flutter](https://img.shields.io/badge/Flutter-3.x-02569B?logo=flutter&logoColor=white)](https://flutter.dev/)
[![Mobile](https://img.shields.io/badge/mobile-iOS%20%7C%20Android-16a34a)](https://github.com/d1vai/d1vai_app/releases)

The companion app supports iOS and Android and includes its own screenshots,
release downloads, and developer guide:

- [d1vai_app repository](https://github.com/d1vai/d1vai_app)
- [Mobile releases](https://github.com/d1vai/d1vai_app/releases)
- [d1v.ai documentation](https://www.d1v.ai/docs/overview)

## Local Runtime

D1V supports a local runtime in addition to the existing cloud runtime.

Role split:

- `opcode-api`: the local runtime server
- `d1v-cli`: installer, launcher, supervisor, connector
- `backend_admin`: control plane and runtime router
- `d1vai`: unified frontend

The frontend never connects directly to the user machine. The local agent opens an outbound connection to D1V cloud.

### Local Runtime Quickstart

1. Install and inspect the local runtime:

```sh
d1v runtime doctor
bash scripts/install-opcode-runtime.sh --home ~/d1v-home
```

2. Pair the machine:

```sh
d1v agent pair
```

Or keep using a pairing code generated in the web UI:

```sh
d1v agent pair --code <pairing-code>
```

3. Start the local runtime:

```sh
d1v agent start
```

4. Create or bind local project directories:

```sh
d1v agent project create --project-id <project_id> --name my-app
d1v agent project import --path ~/work/my-app --project-id <project_id>
d1v agent project bind --project-id <project_id> --path ~/work/my-app
```

Backward-compatible entry:

```sh
d1v agent init-runtime --project-id <project_id> --path ~/work/my-app
```

### Local Runtime Behavior

- Runtime switching affects new sessions only.
- Existing sessions stay pinned to the runtime where they started.
- If a project is bound to local runtime and the device is offline, requests return an explicit local-runtime error instead of silently falling back to cloud.
- Project creation/import flows may still use cloud opcode directly before runtime binding exists.

### Public Expose

CLI free expose does not require a running node agent:

```sh
d1v expose 3000
d1v expose list
d1v expose close <binding_id>
```

Platform node ingress stays on a separate command path:

```sh
d1v node expose 3000 --node-id <platform-node-id>
d1v node expose list
d1v node expose close <binding_id>
```

Current expose modes:

- `cli_free_relay`: returns a public `https://*.cli-free.d1v.dev` URL for login-backed temporary CLI relays
- `cloudflare_tunnel`: returns a public `https://*.node.d1v.dev` URL for platform nodes
- `reverse_relay`: internal fallback mode used by local/customer relays behind the CLI-free entry

`d1v expose` currently targets HTTP traffic. Browser terminal and session WebSocket flows still use the existing backend relay path.

### Platform Node

Platform nodes now use a single control origin for runtime-agent ingress. The recommended bootstrap form is:

```sh
d1v node start --key <platform-node-key> --control-origin https://{your-host-or-name}-node.d1v.dev
```

If `--control-origin` is omitted, the runtime-agent falls back to its own public IP detection and control-plane registration flow.

### Privacy Boundary

Current phase:

- paired devices only
- outbound-only relay
- short-lived pairing code
- stored device public key

Current limitation:

- relay traffic is not zero-knowledge
- platform metadata and chat/session records still follow existing D1V persistence behavior

For deeper architecture details, see [docs/d1v-agent-architecture.md](../docs/d1v-agent-architecture.md).

## Install

Recommended:

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
```

Install page:

```sh
https://d1v.ai/cli-install
```

Alternatives:

```sh
brew install d1vai/tap/d1v
cargo binstall d1v-cli
cargo install --locked d1v-cli
```

After install:

```sh
d1v auth login
d1v project list
d1v github status
```

To authenticate through an existing browser session and save a revocable device
API key, use `d1v auth login --browser`. The browser approves a one-time,
10-minute session; the CLI stores the resulting key in `~/.d1v/config.toml`.

Upgrade later:

```sh
d1v upgrade
d1v upgrade --version v0.1.5
d1v uninstall
```

`d1v upgrade` replaces only the executable. Your login remains in
`~/.d1v/config.toml`; upgrading does not sign you out or copy credentials into
the release archive.

### Global Options

| Option     | Description                | Default         |
| ---------- | -------------------------- | --------------- |
| `--format` | Output format (text, json) | text            |
| `--color`  | Color output               | auto            |
| `--lang`   | Display language           | System / Config |
| `-v`       | Increase log verbosity     | warn            |

### Environment Variables

| Variable          | Description          |
| ----------------- | -------------------- |
| `D1V_API_KEY`     | API key              |
| `D1V_AUTH_TOKEN`  | Auth token           |
| `D1V_BASE_URL`    | API base URL         |
| `D1V_FORMAT`      | Output format        |
| `D1V_LANG`        | Display language     |
| `D1V_LOG_FILE`    | Log file path        |
| `D1V_RECORD_FILE` | HTTP recording file  |
| `NO_COLOR`        | Disable color output |
| `RUST_LOG`        | Log filter           |

### Authentication

| Command           | Description      |
| ----------------- | ---------------- |
| `d1v auth login`  | Log in           |
| `d1v auth logout` | Log out          |
| `d1v auth status` | Show auth status |

### Configuration

| Command            | Description                     |
| ------------------ | ------------------------------- |
| `d1v config show`  | Show current configuration      |
| `d1v config get`   | Get a config value              |
| `d1v config set`   | Set a config value              |
| `d1v config list`  | List available config keys      |
| `d1v config path`  | Print config file path          |
| `d1v config reset` | Reset configuration to defaults |
| `d1v config edit`  | Open config file in editor      |

Available config keys:

| Key        | Description               |
| ---------- | ------------------------- |
| `base_url` | API base URL              |
| `language` | Display language override |

### User

| Command           | Description            |
| ----------------- | ---------------------- |
| `d1v user info`   | Show current user info |
| `d1v user update` | Update user info       |
| `d1v user get`    | Get a public user      |
| `d1v user list`   | List all users         |

### Password

| Command                   | Description    |
| ------------------------- | -------------- |
| `d1v user password set`   | Set a password |
| `d1v user password reset` | Reset password |

### Email

| Command                 | Description   |
| ----------------------- | ------------- |
| `d1v user email bind`   | Bind an email |
| `d1v user email change` | Change email  |

### Invitation & Onboarding

| Command                      | Description                 |
| ---------------------------- | --------------------------- |
| `d1v user invitation accept` | Accept an invitation        |
| `d1v user invitation list`   | List invited users          |
| `d1v user onboard`           | Mark onboarding as complete |

### Activity

| Command             | Description                |
| ------------------- | -------------------------- |
| `d1v user activity` | View prompt daily activity |

### Diagnostics

| Command     | Description            |
| ----------- | ---------------------- |
| `d1v debug` | Show debug information |
| `d1v upgrade` | Check for updates and self-upgrade |
| `d1v uninstall` | Remove the current d1v executable |

## Project Workflows

These commands require authentication. Start with:

```sh
d1v auth status
d1v auth login
```

### Core Resources

| Area | Capability | Start here |
| --- | --- | --- |
| Projects | List, inspect, create, update, delete | `d1v project list` |
| Sessions | Run or continue AI coding sessions | `d1v session run ...` |
| Deployments | Preview, production, status, history, logs | `d1v --prev` |
| Containers | Open a PTY or run one command | `d1v shell` / `d1v exec -- ...` |
| Environment | Read, set, import, export, sync variables | `d1v env list` |
| Database | Inspect schema/data and manage migrations | `d1v db schema ...` |
| GitHub | Bind repositories and import projects | `d1v github status` |
| Expose | Publish a local HTTP port temporarily | `d1v expose 3000` |
| Crons and jobs | Scheduled and delayed callbacks to project routes | `d1v cron ls` |
| Runtime | Pair and run a local runtime | `d1v agent pair` |

### Create A New App

```sh
d1v create my-app                       # default template: remix-neon-auth-pay
d1v create my-app --template html-template
```

Creates a cloud development environment without starting a cloud container,
clones the template into `./my-app`, binds the directory and writes `.env`.
git is required; the installer warns when it is missing.

Inside a bound git workspace, `d1v deploy preview|prod` and `d1v --preview`
push local commits, upload new `.env` keys (platform-managed keys are never
uploaded), and deploy the pushed commit from GitHub without the cloud
container. Use `--remote-workspace` to deploy the cloud workspace instead.

### Initialize A Development Environment

`d1v init` first checks `.env` for `D1V_PROJECT_ID`. For an existing project it
checks cloud variables, asks only about missing services, then merges the
resulting cloud credentials into local `.env`. This also resumes a previous
import after a provider failure without uploading files again.

For a new directory, the interactive default is to create only a development
environment. Select local import with or without background auto-deploy when
you actually want to upload files.

To create only the cloud development environment and bind it to the local
directory without uploading files, use:

```sh
d1v init --mode environment-only
```

For automation, choose integrations explicitly:

```sh
d1v --format json init --mode import-no-deploy --database --pay --no-storage
```

PAI, storage, and email are enabled by default; use `--no-pai`,
`--no-storage`, or `--no-email` to disable them. Pay and Postgres are opt-in
through `--pay` and `--database`.

Project resolution is consistent across project-scoped commands:

```text
explicit project ID
-> current .env: D1V_PROJECT_ID
-> D1V_PROJECT_ID environment variable
-> workspace binding
```

### Container Terminal And Exec

Open an interactive terminal in the project resolved from the current `.env`:

```sh
d1v shell
d1v shell <project_id>
d1v shell --workspace
d1v shell --workspace --organization-id <organization_id>
```

Use `--workspace` to explicitly open workspace-root. A positional project ID always overrides the current directory context.

The interactive terminal requires a TTY and uses the container's native Bash/Zsh completion. For agents, CI, and commands whose output or status must be captured, use non-interactive `d1v exec` and pass argv after `--`:

```sh
d1v exec -- pwd
d1v exec --project-id <project_id> -- npm test
d1v exec --workspace -- pwd
d1v exec --workspace --organization-id <organization_id> -- pwd
d1v --format json exec --project-id <project_id> -- sh -c 'printf ok; printf problem >&2; exit 7'
```

Without `--project-id`, `d1v exec` runs in the project resolved from the current `.env`. Use `--workspace` for workspace-root commands.

Text mode streams remote stdout and stderr to the matching local streams. JSON mode returns `session_id`, `project_id`, `cwd`, `exit_code`, `stdout`, and `stderr`, while the CLI process preserves a nonzero remote exit status. Interactive shell does not support JSON output.

The CLI automatically selects an eligible direct-node connection and otherwise uses the backend relay. It sends an application heartbeat every 20 seconds so long-lived sessions stay active through intermediaries. Shell tickets are short-lived and sent in the WebSocket header, never in the URL or command output. Terminal input and output are not persisted by the terminal service.

Start an AI coding session and choose the engine explicitly when reproducibility matters:

```sh
d1v session run <project_id> --engine codex --prompt "Run tests and fix failures"
d1v session run <project_id> --engine claude --prompt "Review the authentication flow"
```

`--engine` is optional; the backend infers it from the selected model.

### Container Integration Ensure

When a container runtime injects `D1V_API_KEY` (or `D1V_AUTH_TOKEN`), `D1V_BASE_URL`, and `D1V_PROJECT_ID`, agents can enable project integrations on demand without a browser login:

```sh
d1v project ensure database
d1v project ensure db analytics
d1v --format json project ensure pay
```

### Crons And Delayed Jobs

d1v Jobs calls a route of the project on a schedule (`d1v cron`) or once after a delay (`d1v jobs`). Declare crons in `d1v.json`; `d1v deploy` applies them, and `d1v cron sync` applies them without deploying.

```sh
d1v cron ls
d1v cron sync --dry-run          # validate d1v.json and show the diff
d1v cron sync                    # apply, then check every cron route (--no-check skips)
d1v cron check                   # check every enabled cron's route
d1v cron check publish           # one cron, by id or name
d1v cron run publish             # trigger now; `update`, `rm` and `run` take an id or a name
d1v cron logs --status failed
```

`d1v cron check` sends one request without credentials to each cron's route. A route passes when it exists and refuses the unsigned caller with 401 or 403; a missing route, a redirect, or a route that answers anyone is reported with a hint. The command exits 1 when a check fails. `d1v cron sync` runs the same check after syncing and prints a warning per failing route, without failing the sync; with `--format json` the result is under `"checks"`.

### GitHub Handoff

Use CLI first, then jump to web only when setup is required:

```sh
d1v github status
d1v github bind
d1v github installations
d1v github repos --installation-id 123456
```

If GitHub App installation or OAuth binding is incomplete, `d1v github bind` opens the correct handoff page, including `https://d1v.ai/setting?tab=github` when needed.

### Database And Migration Smoke Checklist

After logging in and choosing a project id, the smallest end-to-end validation flow is:

```sh
d1v db token issue <project_id> --scopes db:read,migrate
d1v db schema <project_id>
d1v db rows list <project_id> --schema public --table your_table
d1v db migrate plan <project_id> --sql 'CREATE TABLE IF NOT EXISTS smoke_cli(id serial primary key);'
```

Useful follow-up commands:

```sh
d1v db migrate validate <plan_id>
d1v db migrate approve <plan_id>
d1v db migrate auto-review <approval_id>
```

## Development

### Prerequisites

- [Rust](https://www.rust-lang.org/) (stable 1.95+)
- [Task](https://taskfile.dev/) (optional)

### Build

```sh
cargo build
```

### Test

```sh
cargo test
```

### Run

```sh
cargo run
```

### Install

```sh
cargo install --path d1v-cli
```

## Debugging

### Environment

Check version, config path, and token status:

```sh
d1v debug
```

### Logging

Daily log files are written to `~/.d1v/d1v.YYYY-MM-DD.log`, keeping the last 7 days.

Increase stderr verbosity with `-v` (`-v` info, `-vv` debug, `-vvv` trace):

```sh
d1v -vv auth login
```

`RUST_LOG` is also supported when `-v` is not set:

```sh
RUST_LOG=debug d1v auth login
```

Write logs to a custom file:

```sh
d1v --log-file trace.log auth login
```

### HTTP Recording

Capture HTTP traffic to a JSON file for inspection.

Enable the `record` feature:

```sh
cargo install --path d1v-cli --features record
```

Run with recording:

```sh
d1v --record trace.json auth login
```

Config keys available with the `record` feature:

| Key              | Description                             |
| ---------------- | --------------------------------------- |
| `record.enabled` | Enable recording by default             |
| `record.dir`     | Directory to write recording files into |
