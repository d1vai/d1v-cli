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
  <a href="#社群"><img src="https://img.shields.io/badge/WeChat-07C160?logo=wechat&logoColor=white" alt="d1v WeChat group" /></a>
</p>

<p align="center">
  <sub><a href="README.md">English</a> · <a href="README.zh-Hans.md">简体中文</a></sub>
</p>

<h2 align="center">关掉窗口也能继续干活的本地编程 Agent。</h2>

<p align="center">
  <code>d1vd</code> 是用 Rust 写的开源编程 Agent 守护进程。会话和它的后台任务跑在守护进程里，不依赖窗口，
  进程崩溃也不丢历史。可以用自己的 API key、本地模型，或者你已经在用的 Codex 和 Claude Code。
  需要时，同一个 <code>d1v</code> 命令还能把项目部署到 <a href="https://www.d1v.ai">d1v.ai</a>。
</p>

<h3 align="center"><a href="#三步上手"><ins>开始使用</ins></a> &nbsp;·&nbsp; <a href="docs/headless.md"><ins>无头模式</ins></a> &nbsp;·&nbsp; <a href="docs/commands.zh-Hans.md"><ins>命令参考</ins></a></h3>

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
git diff | d1v agent run -p "Review this change" --provider agent:claude --model sonnet
```

## 功能

- **会话不依赖窗口。** 关掉应用或终端，Agent 继续工作。桌面应用、命令行和 Chrome 扩展连的是同一个
  守护进程，断线重连后从断点接着看。
- **崩溃不丢历史。** 每次工具调用都先记下来再执行。被 `kill -9` 之后，会话标为中断，历史保留，
  不会偷偷重放。
- **模型自己选。** 兼容 OpenAI Chat Completions、OpenAI Responses 或 Anthropic Messages 的接口，
  不用登录的 Ollama 和 LM Studio，或者把本机装好的编程 Agent 命令行当作模型。
- **占用很轻。** Agent 自身的开销很小：在[我们的测试](#性能)里约 15 MB 内存、每次请求约 4k 固定
  token。真正要等的仍然是模型的响应时间。
- **MCP、回退和无头模式。** 支持 stdio 和 Streamable HTTP 的 MCP 服务器，回退时能恢复会话改过的
  文件，还能一次性运行给脚本和 CI 用。
- **默认安全。** 需要批准的操作没人批准就不执行。在任何权限模式下，都不能往 `~/.ssh` 这类受保护目录
  里写文件，删除的文件进废纸篓。
- **不需要账号。** 本地 Agent 不用登录 d1v.ai。

## 支持的模型和 Agent

<p align="center">
  <kbd>Claude Code</kbd> &nbsp; <kbd>Codex</kbd> &nbsp; <kbd>GitHub Copilot</kbd> &nbsp; <kbd>OpenCode</kbd> &nbsp; <kbd>CodeBuddy</kbd> &nbsp;
  <kbd>Google Antigravity</kbd> &nbsp; <kbd>DeepSeek Harness</kbd> &nbsp; <kbd>MiniMax Code</kbd> &nbsp; <kbd>ZCode</kbd> &nbsp;
  <kbd>Ollama</kbd> &nbsp; <kbd>LM Studio</kbd> &nbsp; <kbd>vLLM</kbd> &nbsp; <kbd>+ 任何兼容 OpenAI 或 Anthropic 的接口</kbd>
</p>

## 性能

这些数字是 Agent 自身的开销，不是你拿到答案要等多久。所有 Agent 都连同一个立即回复的脚本化
本地模型，所以不含模型延迟，也不代表回答质量。实际使用时，大部分时间花在模型响应上，通常要几秒。
自身开销的差别主要体现在：脚本里跑大量短任务时、笔记本上的内存占用，以及恢复长会话的速度。
测试机器：Apple M4、24 GB、macOS 27.2，2026-12-22。

| Agent | 每个问题的自身开销（不含模型时间） | 峰值内存 | 工具数 | 每次请求固定 token |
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

接真实模型时差距会小很多。按估算（未实测），模型回复需要 3 秒时，d1vd 约 3.0 秒得到回答，Claude Code 约 3.25 秒，Codex 约 3.7 秒。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/bench/agents-dark.svg">
  <img alt="d1vd、Claude Code、Codex、pi、OpenCode、CodeBuddy 的每个问题自身开销（不含模型时间）、峰值内存、每次请求固定体积和长会话恢复对比" src="docs/bench/agents-light.svg" width="100%">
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
   [Apple 芯片](https://github.com/d1vai/d1v-app/releases/download/v2.0.4/D1V-AppleSilicon.dmg)、
   [Intel Mac](https://github.com/d1vai/d1v-app/releases/download/v2.0.4/D1V-Intel.dmg) 或
   [Windows](https://github.com/d1vai/d1v-app/releases/tag/windows-v2.0.1)（未签名预览版）。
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

## 社群

- **X：** 关注 [@d1v_lab](https://x.com/d1v_lab)，获取版本发布和动态。
- **LinkedIn：** [d1v](https://www.linkedin.com/company/d1v)
- **Pinterest：** [d1vlab](https://www.pinterest.com/d1vlab/)
- **微信：** 扫码加入微信群或关注公众号。群满或二维码过期时，可以添加小助手微信 `d1v_lab`。

<table>
  <tr>
    <td align="center"><img src="https://qr-shelf.agentic-soci-0677.chatgpt.site/img/231f2442-19e9-4b11-8477-943e229b5f40.png" alt="d1v 微信群二维码" width="180" /><br /><sub>微信群</sub></td>
    <td align="center"><img src="https://qr-shelf.agentic-soci-0677.chatgpt.site/img/10a33537-82a3-4da6-ba87-be2787ebb03f.png" alt="d1v 公众号二维码" width="180" /><br /><sub>公众号</sub></td>
  </tr>
</table>

- **问题和建议：** 提到 [Issues](https://github.com/d1vai/d1v-cli/issues)。
- **支持我们：** 点一个 [Star](https://github.com/d1vai/d1v-cli)，能让更多人看到这个项目。

## 参与贡献

欢迎提交 PR。构建、测试和提交流程见 [CONTRIBUTING.zh-Hans.md](CONTRIBUTING.zh-Hans.md)。

<a href="https://github.com/d1vai/d1v-cli/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=d1vai/d1v-cli" alt="d1v-cli 的贡献者" />
</a>

## Star 增长

<a href="https://star-history.com/#d1vai/d1v-cli&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=d1vai/d1v-cli&type=Date&theme=dark" />
    <img alt="d1vai/d1v-cli 的 Star 增长曲线" src="https://api.star-history.com/svg?repos=d1vai/d1v-cli&type=Date" width="100%" />
  </picture>
</a>

## 许可证

[MIT](LICENSE)
