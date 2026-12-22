<div align="center">

# d1v-cli

**Rust 写的编程 Agent 守护进程：20 ms 出答案，空闲只占 4 MB，什么模型都能接。**

关掉窗口会话照常运行，进程崩溃也不丢历史。可以用自己的 API key、本地模型，或者你已经在用的
Codex 和 Claude Code。

[![CI](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml/badge.svg)](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml)
[![Release](https://img.shields.io/github/v/release/d1vai/d1v-cli?display_name=tag)](https://github.com/d1vai/d1v-cli/releases)
[![crates.io](https://img.shields.io/crates/v/d1v-cli)](https://crates.io/crates/d1v-cli)
[![License](https://img.shields.io/github/license/d1vai/d1v-cli)](LICENSE)

**[English](README.md)** | **[简体中文](README.zh-Hans.md)**

[性能](#性能) · [上手](#三步上手) · [无头模式](docs/headless.md) · [本地模型](#ollama-和-lm-studio无需登录) · [MCP](docs/mcp.md) · [设计](#设计) · [命令参考](docs/commands.zh-Hans.md)

</div>

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
git diff | d1v agent run -p "Review this change" --provider agent:claude --model sonnet
```

- **又小又快。** 回答一个问题 20 ms，内存 14–17 MB；同一台机器、同一个脚本化模型下，Claude Code
  是 247 ms、约 130 MB（[测试方法](#性能)）。
- **不依赖窗口。** 关掉应用或终端，会话和它的后台任务仍在 `d1vd` 里运行。被 `kill -9` 之后，
  历史保留，没跑完的工具调用标为中断，不会被偷偷重放。
- **什么模型都能接。** 兼容 OpenAI Chat Completions、OpenAI Responses 或 Anthropic Messages
  的接口；不用登录的 Ollama 和 LM Studio；也可以把本机装好的 Codex、Claude Code、Copilot、
  OpenCode 命令行当作模型来用。
- **该有的都有。** 支持 stdio 和 Streamable HTTP 的 MCP 服务器、能恢复文件的回退、给脚本和 CI
  用的无头模式。
- **不需要账号。** 本地 Agent 不用登录 d1v.ai。需要时，同一个 `d1v` 命令还能把项目部署到
  [d1v.ai](https://www.d1v.ai)。

守护进程支持 macOS、Windows 和 Linux。[D1V 桌面应用](https://github.com/d1vai/d1vai_app)
（Mac 和 Windows）是它的图形界面，安装包里已经带上了守护进程。

## 性能

在同一台机器上测得（Apple M4、24 GB、macOS 27.2，2026-12-22）。所有 Agent 都连同一个脚本化的
本地模型，所以数字反映的是 Agent 自身的开销，不含模型延迟，也不代表回答质量。

| Agent | 回答一个问题 | 峰值内存 | 工具数 | 每次请求固定 token |
|---|---:|---:|---:|---:|
| **d1vd 0.1.55** | **20 ms**（守护进程已在运行时 2 ms） | **14–17 MB** | 11 | 约 4.0k |
| Claude Code 2.1.353 | 247 ms | 124–135 MB | 12 | 约 12.7k |
| Codex 0.167.0 | 698 ms | 126–134 MB | 10 | 约 9.6k |
| OpenCode 2.5.1 | 972 ms | 437–439 MB | 12 | 约 5.2k |
| pi 0.79.10 | 733 ms* | 179–185 MB | 4 | 约 1.4k |
| CodeBuddy 2.191.3 | 2.7 s | 607 MB | 23 | 约 25.8k |

“固定 token”指每次请求都要带上的系统提示和工具定义，按字节数除以 4 估算。CodeBuddy 是
WorkBuddy 底层的命令行工具。
\* pi 的数字来自当天较早、机器更空闲时的一轮；正式记录的那一轮是 2.6 秒。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/bench/agents-dark.svg">
  <img alt="d1vd、Claude Code、Codex、pi、OpenCode、CodeBuddy 的回答耗时、峰值内存、每次请求固定体积和长会话恢复对比" src="docs/bench/agents-light.svg" width="100%">
</picture>

- **空闲：** 120 秒内占 4.0 MB 内存，CPU 0.00%。10 个会话加 20 个后台任务，守护进程只多用
  5.9 MB，任务自己的进程另算。
- **恢复 5 万事件的会话：** `d1vd` 174 ms 发出第一次模型请求，内存 155 MB。Claude Code 1.0 秒、
  249 MB，Codex 1.0 秒、259 MB，pi 1.1 秒、395 MB。它们的时间包含进程启动，`d1vd` 则已在运行。
- **崩溃：** 工具执行到一半时 `kill -9`，会话会标为中断，历史保留，任务被回收。这一项只测了
  `d1vd`。

方法、脚本和原始数据见 [bench/RESULTS.md](bench/RESULTS.md)。任务完成率（Terminal-Bench）还没有测。

## 三步上手

1. **安装应用。** 下载 D1V：
   [Apple 芯片](https://github.com/d1vai/d1vai_app/releases/download/v2.0.3/D1V-AppleSilicon.dmg)、
   [Intel Mac](https://github.com/d1vai/d1vai_app/releases/download/v2.0.3/D1V-Intel.dmg) 或
   [Windows](https://github.com/d1vai/d1vai_app/releases/tag/windows-v2.0.1)（未签名预览版）。
2. **选模型。** 点“不登录，使用本地工作台”，然后在“设置 > 模型服务商”里添加：可以填自己的 API key，
   也可以连本地服务。
3. **开始会话。** 选一个文件夹，发出第一条消息。Agent 干活时可以关掉应用，会话会在守护进程里
   继续运行。

### 在终端里使用

`d1v` 命令里包含同一个守护进程。macOS 和 Linux：

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
d1v daemon run       # 在前台运行；桌面应用会自己启动守护进程
d1v daemon status    # 查看会话和运行中的任务
```

Windows 请从 [Releases](https://github.com/d1vai/d1v-cli/releases) 下载 zip。也可以用 Homebrew 或
Cargo，见[其他安装方式](docs/commands.zh-Hans.md#安装)。

无界面模式执行一条提示词后退出，适合脚本和 CI。`--format` 可选 `text`、`json` 或
`stream-json`。运行时没有人可以批准操作，需要批准的一律拒绝；用 `--permission-mode` 决定
Agent 可以做什么。见 [docs/headless.md](docs/headless.md)。

```sh
git diff | d1v agent run -p "审查这次改动" --format json
```

### 部署到 d1v.ai

部署需要 d1v.ai 账号，本地 Agent 不需要。

```sh
d1v auth login --browser
d1v --preview
d1v --prod
```

CLI 还能管理项目、环境变量、数据库、定时任务和云端容器，完整内容见
[命令参考](docs/commands.zh-Hans.md)。

## Ollama 和 LM Studio，无需登录

连接本地服务不需要 d1v.ai 账号，也不需要 API key。在应用里打开“设置 > 模型服务商”，点 **Ollama** 或
**LM Studio**，地址会自动填好。

| 服务 | 地址 |
|---|---|
| Ollama | `http://localhost:11434/v1` |
| LM Studio | `http://localhost:1234/v1` |
| 局域网里的 vLLM 或其他 OpenAI 兼容服务 | `http://<host>:<port>/v1` |

不用桌面应用时，在守护进程的数据目录里写一个 `providers.json`，守护进程会自己向服务查询模型列表：

```json
{
  "default": "ollama",
  "profiles": [
    { "id": "ollama", "name": "Ollama", "base_url": "http://localhost:11434/v1" }
  ]
}
```

数据目录在 macOS 上是 `~/Library/Application Support/ai.d1v/local`，Windows 上是
`%LOCALAPPDATA%\ai.d1v\local`，Linux 上是 `~/.d1v/local`。用 `D1V_LOCAL_HOME` 可以换到别处。

## 设计

### 设计原则

- **守护进程比窗口活得久。** 应用退出后，会话和后台任务继续运行。客户端重新连上时，从上次断开的
  事件接着读。
- **统一的任务模型。** 所有持续运行的东西都由任务监督器启动，并记录来自哪个会话、回合和子 Agent。
  所以一个页面就能列出全部后台任务，停止任务时它启动的进程也一起停。
- **先记录，再执行。** 工具调用在运行前先写入存储。崩溃后，未完成的调用标为中断，不会重放。
- **默认拒绝。** 需要审批的工具调用，没人审批就不执行。其他会话的消息、工具输出、文件和网页都
  不能授权。
- **有上限，分页读。** 事件队列有上限，任务输出从末尾读，历史按页读。
- **请求精简。** 固定的提示词和工具列表保持在约 4k token。不常用的会话和任务工具，等模型通过
  `more_tools` 要时才发送。
- **模块之间只靠契约。** Agent 循环、工具、任务监督器和存储互不依赖，只共享 `d1v-core` 里的 trait
  和 `d1v-proto` 里的协议类型。

在 macOS 上，除非会话有完全访问权限，shell 命令都在 Seatbelt 沙箱里运行，可写入的位置受限。
Windows 和 Linux 没有这层沙箱；在 Windows 上，除非会话有完全访问权限，每条 shell 命令都要审批。

### 扩展 Agent

目前 Agent 会读取 `AGENTS.md` 和 `CLAUDE.md` 里的说明，以及 `.d1v/commands/` 和
`.claude/commands/` 里用 Markdown 写的自定义斜杠命令。它还能通过
[D1V 扩展](d1v-chrome/README.md)使用你自己的 Chrome。

Agent 可以使用 MCP 服务提供的工具，支持 stdio 和 Streamable HTTP。仓库里 `.mcp.json` 定义的
服务，要你批准该定义后才会启动。目前不支持 OAuth。见 [docs/mcp.md](docs/mcp.md)。

```sh
d1v agent mcp add files -- npx -y @modelcontextprotocol/server-filesystem ~/Documents
```

回退功能把会话带回之前的某条消息，可以只恢复对话、只恢复文件，或两者一起恢复。文件恢复只
针对会话用编辑工具改过的文件；之后被别的程序改过的文件会保留原样并列出，shell 命令造成的
改动不会撤销。

hooks 和原生加载技能（skills）在计划中，还没有实现。

### 架构

```mermaid
flowchart TB
  app["D1V 应用<br/>macOS、Windows"] --> daemon
  cli["d1v 命令行"] --> daemon
  chrome["Chrome 扩展<br/>d1v-chrome"] --> daemon
  daemon["d1vd：服务端、审批、会话运行<br/>d1v-daemon"]
  daemon --> agent["Agent 循环<br/>d1v-agent"]
  daemon --> tools["工具与权限<br/>d1v-tools"]
  daemon --> tasks["任务监督器<br/>d1v-tasks"]
  daemon --> store["SQLite 存储<br/>d1v-store"]
  agent --> contracts["共享契约<br/>d1v-core、d1v-proto"]
  tools --> contracts
  tasks --> contracts
  store --> contracts
  agent --> models["模型接口"]
  cli --> cloud["d1v.ai"]
```

整个项目是一个 Rust 工作区。客户端用 JSON-RPC 2.0 和守护进程通信，走 Unix socket，Windows 上走命名
管道。各 crate 的约定见 [docs/local-daemon/ARCHITECTURE.md](docs/local-daemon/ARCHITECTURE.md)。

## 参与贡献

需要 Rust 1.95 或更高版本。提交 PR 前请运行 `cargo fmt --all` 和 `cargo test --workspace`，并阅读
[AGENTS.md](AGENTS.md) 里的工作规则。构建和调试说明见[命令参考](docs/commands.zh-Hans.md#开发)。
问题请提到 [Issues](https://github.com/d1vai/d1v-cli/issues)。

## 许可证

[MIT](LICENSE)
