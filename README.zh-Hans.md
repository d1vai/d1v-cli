<div align="center">

# D1V CLI

[d1v.ai](https://www.d1v.ai/) 的项目部署、远程终端与 AI coding 命令行工具。

[![CI](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml/badge.svg)](https://github.com/d1vai/d1v-cli/actions/workflows/ci.yaml)
[![Release](https://img.shields.io/github/v/release/d1vai/d1v-cli?display_name=tag)](https://github.com/d1vai/d1v-cli/releases)
[![crates.io](https://img.shields.io/crates/v/d1v-cli)](https://crates.io/crates/d1v-cli)
[![Homebrew](https://img.shields.io/homebrew/v/d1v?tap=d1vai%2Ftap)](https://github.com/d1vai/homebrew-tap)
[![License](https://img.shields.io/github/license/d1vai/d1v-cli)](LICENSE)
[![Stars](https://img.shields.io/github/stars/d1vai/d1v-cli)](https://github.com/d1vai/d1v-cli/stargazers)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange)](https://www.rust-lang.org/)

默认识别当前项目，支持 Codex、Claude Code、云端 Runtime 与本地 Runtime。
<samp>

**[English](README.md)** ┃ **[简体中文](README.zh-Hans.md)**

</samp>

</div>

## 命令

运行 `d1v --help` 查看所有可用命令。

在当前目录快速部署，无需重复填写项目 ID：

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
d1v auth login --browser
d1v --preview   # 或：d1v --prev
d1v --prod
```

CLI 会优先从当前目录的 `.env` 读取 `D1V_PROJECT_ID`，然后回退到进程环境变量和
`.d1v/project.json`。显式 project ID 始终优先；交互终端无法解析时可从项目选择器中选择。
随后云端环境变量会合并到 `.env`，冲突时默认保留本地值。

## 编程 Agent Skill

官方且可版本化的 d1v Skill 位于
[`skills/d1v/SKILL.md`](skills/d1v/SKILL.md)。它为 Codex 和 Claude Code
提供项目工作区、容器命令、Preview 部署和经用户确认的生产发布操作指引。

curl 安装器默认使用 `--install-skill auto`：它只会为 `PATH` 中已经存在的
Codex 和 Claude Code 安装 Skill，不会安装这两个 Agent；若都未检测到则不写入
任何文件并正常成功。手动执行时也建议使用：

```sh
d1v skill install --agent auto
```

需要明确指定目标时可使用 `--agent codex`、`--agent claude` 或 `--agent all`。
Skill 分别写入 `${CODEX_HOME:-~/.codex}/skills/d1v` 和
`${CLAUDE_CONFIG_DIR:-~/.claude}/skills/d1v`。内容相同不会重写；已有不同内容
时会先在同一目录备份为 `SKILL.md.d1v-backup-<UTC timestamp>`，再替换。旧地址
`https://www.d1v.ai/cli-skill.md` 保持可用，并会重定向到这份官方文件。

## 架构

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/architecture-dark.svg">
  <img alt="d1v-cli 架构：客户端通过 Unix socket 连接 d1vd 守护进程；内部的服务端、Agent 循环、工具、任务监督器和存储通过共享契约协作" src="docs/architecture-light.svg" width="100%">
</picture>

`d1v-cli` 是一个 Rust 工作区。`d1v` 命令连接 d1v.ai 云端。本地守护进程 `d1vd` 在
你的 Mac 上为 D1V App、命令行和 Chrome 扩展运行编程 Agent 会话。客户端通过 Unix
socket 用 JSON-RPC 2.0 连接。每个事件都带序号，客户端断线重连后从断点继续。各 crate
的约定见 [docs/local-daemon/ARCHITECTURE.md](docs/local-daemon/ARCHITECTURE.md)。

### 设计思想

- **守护进程比窗口活得久。** App 退出后，会话和后台任务继续运行，网页端和 iPhone
  可以查看和接管。没事做时守护进程只占 4 MB，不用 CPU。
- **统一的任务模型。** 所有持续运行的东西都是任务监督器启动的任务，并记录来源（会话、
  回合、子 Agent）。工具不能自己启动进程。所以一个页面能列出所有会话的后台任务，
  停止会话也不会留下孤儿进程。
- **先记录，再执行。** 工具调用在运行前先写入存储。崩溃后，未完成的调用被标为中断，
  会话历史保留，不会意外重放。
- **默认拒绝。** 没人审批的工具调用不会执行。只有用户本人能授权；其他会话的消息、
  工具输出、文件和网页内容都只当数据。删除的文件进废纸篓，撤销只动本会话改过的东西。
- **有上限、分页读。** 事件队列有上限，任务输出只读末尾，历史按页读取，所以 5 万事件
  的会话不到 0.2 秒就能恢复。
- **每次请求都精简。** 固定的提示词和工具列表保持在约 4k token。不常用的工具只在
  模型通过 `more_tools` 要时才发送。
- **模块之间只靠契约。** Agent 循环、工具、任务监督器和存储互不依赖，只共享
  `d1v-core` 里的 trait 和 `d1v-proto` 里的协议类型，由守护进程组装。每一块都能单独
  测试。
- **扩展口子少。** 只通过 MCP、技能和 hooks 扩展，不做插件市场。

## 性能

D1V 的本地 Agent `d1vd` 是一个 Rust 守护进程。我们在同一台机器上（Apple M4、
24 GB、macOS 27.2，2026-12-22）把它和其他编程 Agent 放在一起测。所有 Agent 都连
同一个脚本化的本地模型，所以数字反映的是 Agent 自身的开销，不含模型延迟，也不代表
回答质量。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/bench/agents-dark.svg">
  <img alt="d1vd、Claude Code、Codex、pi、OpenCode、CodeBuddy 的回答耗时、峰值内存、每次请求固定体积和长会话恢复对比" src="docs/bench/agents-light.svg" width="100%">
</picture>

| Agent | 回答一个问题 | 峰值内存 | 工具数 | 每次请求固定 token |
|---|---:|---:|---:|---:|
| **d1vd 0.1.55** | **20 ms**（守护进程已在运行时 2 ms） | **14–17 MB** | 11 | 约 4.0k |
| Claude Code 2.1.353 | 247 ms | 124–135 MB | 12 | 约 12.7k |
| Codex 0.167.0 | 698 ms | 126–134 MB | 10 | 约 9.6k |
| OpenCode 2.5.1 | 972 ms | 437–439 MB | 12 | 约 5.2k |
| pi 0.79.10 | 733 ms | 179–185 MB | 4 | 约 1.4k |
| CodeBuddy 2.191.3 | 2.7 s | 607 MB | 23 | 约 25.8k |

“固定 token”指每次请求都要带上的系统提示和工具定义，按字节数除以 4 估算。`d1vd`
把不常用的会话和任务工具放在一个很小的 `more_tools` 查询后面，模型用到时才发送。
CodeBuddy 是 WorkBuddy 底层的命令行工具。pi 的耗时在机器空闲时约 0.7 秒，繁忙时
到 2.6 秒。

同一轮测试的其他结果：

- 空闲守护进程：120 秒内 4.0 MB 内存、CPU 0.00%。10 个会话加 20 个后台任务只多用
  5.9 MB。
- 恢复 5 万事件的会话：`d1vd` 174 ms 发出第一次模型请求，内存 155 MB。Claude Code
  1.0 秒、249 MB，Codex 1.0 秒、259 MB，pi 1.1 秒、395 MB，它们的时间包含进程启动。
- 停止一个会派生子进程的命令：只有 pi 留下了孤儿进程。
- 工具执行中途 `kill -9` 守护进程，`d1vd` 能恢复：会话标为中断，历史保留，任务被
  回收。另一个会话想写已被占用的文件时会被拒绝。

脚本、方法和原始数据见 [bench/RESULTS.md](bench/RESULTS.md)。用
`python3 bench/agents/run.py` 重跑，用 `python3 bench/charts/make_charts.py` 重画图表。

## D1V 移动端

配合 [`d1vai_app`](https://github.com/d1vai/d1vai_app) 使用 D1V。它是 d1v.ai
官方开源 Flutter 客户端：CLI 适合本地开发和 CI，移动端适合在离开电脑时创建项目、
继续 AI 会话、查看文件、监控部署和管理工作区。

[![d1vai_app Stars](https://img.shields.io/github/stars/d1vai/d1vai_app?label=d1vai_app%20stars)](https://github.com/d1vai/d1vai_app/stargazers)
[![Flutter](https://img.shields.io/badge/Flutter-3.x-02569B?logo=flutter&logoColor=white)](https://flutter.dev/)
[![Mobile](https://img.shields.io/badge/mobile-iOS%20%7C%20Android-16a34a)](https://github.com/d1vai/d1vai_app/releases)

移动端支持 iOS 和 Android，并提供截图、发布下载和开发者指南：

- [d1vai_app 仓库](https://github.com/d1vai/d1vai_app)
- [移动端发布版](https://github.com/d1vai/d1vai_app/releases)
- [d1v.ai 文档](https://www.d1v.ai/docs/overview)

## 本地 Runtime

D1V 现在同时支持云端 runtime 和本地 runtime。

职责划分：

- `opcode-api`：本地 runtime server
- `d1v-cli`：安装器、启动器、守护器、接入器
- `backend_admin`：控制面与 runtime 路由器
- `d1vai`：统一前端

前端不会直连用户机器。本地 agent 会主动向 D1V 云端建立出站连接。

### 本地 Runtime 快速开始

1. 安装并检查本地 runtime：

```sh
d1v runtime doctor
bash scripts/install-opcode-runtime.sh --home ~/d1v-home
```

2. 绑定设备：

```sh
d1v agent pair
```

或者继续使用 Web UI 里生成的 pairing code：

```sh
d1v agent pair --code <pairing-code>
```

3. 启动本地 runtime：

```sh
d1v agent start
```

4. 创建或绑定本地项目目录：

```sh
d1v agent project create --project-id <project_id> --name my-app
d1v agent project import --path ~/work/my-app --project-id <project_id>
d1v agent project bind --project-id <project_id> --path ~/work/my-app
```

兼容入口：

```sh
d1v agent init-runtime --project-id <project_id> --path ~/work/my-app
```

### 本地 Runtime 行为规则

- runtime 切换只影响新 session。
- 已经开始的 session 会固定在原 runtime 上。
- 如果项目绑定到本地 runtime，但设备离线，平台会返回明确错误，不会静默回退到云端。
- 创建项目、导入项目这类 runtime binding 尚未形成的 provisioning 流程，仍可能直接走 cloud opcode。

### Public Expose

CLI 免费 expose 不需要运行 node agent：

```sh
d1v expose 3000
d1v expose list
d1v expose close <binding_id>
```

平台节点 ingress 使用独立的命令路径：

```sh
d1v node expose 3000 --node-id <platform-node-id>
d1v node expose list
d1v node expose close <binding_id>
```

当前 expose 模式：

- `cli_free_relay`：为已登录 CLI 的临时 relay 返回公开的 `https://*.cli-free.d1v.dev` URL
- `cloudflare_tunnel`：为平台节点返回公开的 `https://*.node.d1v.dev` URL
- `reverse_relay`：CLI 免费入口内部用于本地/用户 relay 的回退模式

`d1v expose` 当前只面向 HTTP 服务。浏览器 terminal 和 session WebSocket 仍然继续走现有后端 relay。

### 平台节点

平台节点现在使用单一 control origin 作为 runtime-agent 入口。推荐启动方式：

```sh
d1v node start --key <platform-node-key> --control-origin https://{your-host-or-name}-node.d1v.dev
```

如果不传 `--control-origin`，runtime-agent 会继续走公网 IP 检测和控制面注册流程。

### 隐私边界

当前阶段：

- 只允许已配对设备
- 仅出站 relay
- pairing code 短时有效
- 平台保存设备 public key

当前限制：

- relay 链路还不是零知识
- 平台侧仍会按现有 D1V 逻辑持久化必要的 metadata 与 chat/session 记录

更完整的架构说明见 [docs/d1v-agent-architecture.md](../docs/d1v-agent-architecture.md)。

## 安装

推荐方式：

```sh
curl -fsSL https://d1v.ai/install/d1v-cli.sh | bash
```

安装页面：

```sh
https://d1v.ai/cli-install
```

备选方式：

```sh
brew install d1vai/tap/d1v
cargo binstall d1v-cli
cargo install --locked d1v-cli
```

安装后：

```sh
d1v auth login
d1v project list
d1v github status
```

如需复用已有浏览器登录状态并保存一个可撤销的设备 API key，可使用
`d1v auth login --browser`。浏览器只批准一个有效期 10 分钟的一次性会话；CLI 会将
生成的 key 保存到 `~/.d1v/config.toml`。

后续升级：

```sh
d1v upgrade
d1v upgrade --version v0.1.5
d1v uninstall
```

`d1v upgrade` 只替换可执行文件。登录凭据保存在 `~/.d1v/config.toml`，升级不会退出登录，也不会把凭据复制到发布包中。

### 全局选项

| 选项       | 描述                  | 默认值      |
| ---------- | --------------------- | ----------- |
| `--format` | 输出格式 (text, json) | text        |
| `--color`  | 颜色输出              | auto        |
| `--lang`   | 显示语言              | 系统 / 配置 |
| `-v`       | 提高日志详细程度      | warn        |

### 环境变量

| 变量              | 描述          |
| ----------------- | ------------- |
| `D1V_API_KEY`     | API 密钥      |
| `D1V_AUTH_TOKEN`  | 认证令牌      |
| `D1V_BASE_URL`    | API 基础地址  |
| `D1V_FORMAT`      | 输出格式      |
| `D1V_LANG`        | 显示语言      |
| `D1V_LOG_FILE`    | 日志文件路径  |
| `D1V_RECORD_FILE` | HTTP 录制文件 |
| `NO_COLOR`        | 禁用颜色输出  |
| `RUST_LOG`        | 日志过滤器    |

### 认证

| 命令              | 描述         |
| ----------------- | ------------ |
| `d1v auth login`  | 登录         |
| `d1v auth logout` | 退出登录     |
| `d1v auth status` | 查看认证状态 |

### 配置

| 命令               | 描述                 |
| ------------------ | -------------------- |
| `d1v config show`  | 显示当前配置         |
| `d1v config get`   | 获取配置项值         |
| `d1v config set`   | 设置配置项值         |
| `d1v config list`  | 列出所有配置项       |
| `d1v config path`  | 显示配置文件路径     |
| `d1v config reset` | 将配置重置为默认值   |
| `d1v config edit`  | 用编辑器打开配置文件 |

可用配置项：

| 键         | 描述         |
| ---------- | ------------ |
| `base_url` | API 基础地址 |
| `language` | 显示语言覆盖 |

### 用户

| 命令              | 描述             |
| ----------------- | ---------------- |
| `d1v user info`   | 查看当前用户信息 |
| `d1v user update` | 更新用户信息     |
| `d1v user get`    | 查看公开用户     |
| `d1v user list`   | 列出所有用户     |

### 密码

| 命令                      | 描述     |
| ------------------------- | -------- |
| `d1v user password set`   | 设置密码 |
| `d1v user password reset` | 重置密码 |

### 邮箱

| 命令                    | 描述     |
| ----------------------- | -------- |
| `d1v user email bind`   | 绑定邮箱 |
| `d1v user email change` | 更换邮箱 |

### 邀请与引导

| 命令                         | 描述         |
| ---------------------------- | ------------ |
| `d1v user invitation accept` | 接受邀请     |
| `d1v user invitation list`   | 查看邀请列表 |
| `d1v user onboard`           | 标记引导完成 |

### 活动统计

| 命令                | 描述             |
| ------------------- | ---------------- |
| `d1v user activity` | 查看每日活动统计 |

### 诊断

| 命令        | 描述         |
| ----------- | ------------ |
| `d1v debug` | 显示调试信息 |
| `d1v upgrade` | 检查更新并自升级 |
| `d1v uninstall` | 移除当前 d1v 可执行文件 |

## 项目工作流

以下命令都依赖登录态，建议先执行：

```sh
d1v auth status
d1v auth login
```

### 核心资源

| 领域 | 能力 | 从这里开始 |
| --- | --- | --- |
| 项目 | 列出、查看、创建、更新、删除项目 | `d1v project list` |
| 会话 | 启动或继续 AI coding 会话 | `d1v session run ...` |
| 部署 | Preview、生产发布、状态、历史、日志 | `d1v --prev` |
| 容器 | 打开 PTY 或执行单条命令 | `d1v shell` / `d1v exec -- ...` |
| 环境变量 | 查看、设置、导入、导出、同步变量 | `d1v env list` |
| 数据库 | 查看 schema/data，管理迁移 | `d1v db schema ...` |
| GitHub | 绑定仓库、导入项目 | `d1v github status` |
| Expose | 临时公开本地 HTTP 端口 | `d1v expose 3000` |
| 定时与延迟任务 | 按计划或延迟回调项目路由 | `d1v cron ls` |
| Runtime | 配对并运行本地 Runtime | `d1v agent pair` |

### 初始化开发环境

`d1v init` 会先检查 `.env` 是否已有 `D1V_PROJECT_ID`。已有项目只检查缺失的
云端环境变量并询问对应服务，然后把凭证合并写入本地 `.env`；供应商初始化失败后
重跑也会继续该项目，不会重复上传文件。

新目录的交互默认是只初始化开发环境。只有明确需要上传文件时，才选择本地导入并
决定是否后台自动部署。

只创建云端开发环境并绑定当前目录、不上传本地文件时，运行：

```sh
d1v init --mode environment-only
```

自动化场景可用 flags 固定选择：

```sh
d1v --format json init --mode import-no-deploy --database --pay --no-storage
```

PAI、存储和邮箱默认开启；`--no-pai`、`--no-storage`、`--no-email` 可关闭，
支付和 Postgres 分别通过 `--pay`、`--database` 开启。

所有项目级命令使用统一的项目解析顺序：

```text
显式 project ID
-> 当前目录 .env: D1V_PROJECT_ID
-> D1V_PROJECT_ID 环境变量
-> workspace binding
```

### 容器终端与命令执行

可以进入当前 `.env` 指定的项目目录：

```sh
d1v shell
d1v shell <project_id>
d1v shell --workspace
d1v shell --workspace --organization-id <organization_id>
```

`d1v shell` 会优先读取当前目录 `.env`。需要明确进入 workspace 根目录时使用 `--workspace`；位置参数中的项目 ID 始终优先。

交互终端要求 TTY，并直接使用容器内 Bash/Zsh 的原生自动补全。Agent、CI 以及需要捕获输出或退出状态的任务应使用非交互 `d1v exec`，把 argv 放在 `--` 后传入：

```sh
d1v exec -- pwd
d1v exec --project-id <project_id> -- npm test
d1v exec --workspace -- pwd
d1v exec --workspace --organization-id <organization_id> -- pwd
d1v --format json exec --project-id <project_id> -- sh -c 'printf ok; printf problem >&2; exit 7'
```

不传 `--project-id` 时，`d1v exec` 会从当前 `.env` 解析项目；需要 workspace 根目录时使用 `--workspace`。

文本模式会把远端 stdout、stderr 分别流式写到本地对应输出流。JSON 模式稳定返回 `session_id`、`project_id`、`cwd`、`exit_code`、`stdout` 和 `stderr`，同时 CLI 进程会保留远端的非零退出码。交互式 shell 不支持 JSON 输出。

CLI 会自动选择符合条件的 direct-node 连接，否则回退到后端 relay；每 20 秒发送一次应用层 heartbeat，避免长时间 session 被中间网络设备误清理。Shell ticket 有效期很短，只通过 WebSocket header 发送，不会进入 URL 或命令输出。终端服务不会持久化终端输入和输出内容。

针对项目启动 AI coding 会话并选择引擎：

```sh
d1v session run <project_id> --engine codex --prompt "运行测试并修复失败"
d1v session run <project_id> --engine claude --prompt "审查认证流程"
```

`--engine` 可以省略，后端会根据模型推断；需要可复现时建议显式指定。

### 容器内按需启用集成

当容器运行时注入了 `D1V_API_KEY`（或 `D1V_AUTH_TOKEN`）、`D1V_BASE_URL`、`D1V_PROJECT_ID` 之后，agent 可以直接按需启用项目集成，不需要再走浏览器登录：

```sh
d1v project ensure database
d1v project ensure db analytics
d1v --format json project ensure pay
```

### 定时任务与延迟任务

d1v Jobs 按计划（`d1v cron`）或在延迟后一次性（`d1v jobs`）回调项目的某个路由。在 `d1v.json` 中声明 cron；`d1v deploy` 会应用它们，`d1v cron sync` 则不部署直接应用。

```sh
d1v cron ls
d1v cron sync --dry-run          # 校验 d1v.json 并显示差异
d1v cron sync                    # 应用，然后检查每个 cron 路由（--no-check 跳过）
d1v cron check                   # 检查所有已启用 cron 的路由
d1v cron check publish           # 检查单个 cron，可用 id 或名称
d1v cron run publish             # 立即触发；`update`、`rm`、`run` 都接受 id 或名称
d1v cron logs --status failed
```

`d1v cron check` 会向每个 cron 的路由发送一次不带凭证的请求。路由存在并以 401 或 403 拒绝未签名的调用方即为通过；路由不存在、发生重定向或对任何人都正常响应时，会连同提示一起报告。只要有一项检查失败，命令以退出码 1 结束。`d1v cron sync` 在同步后执行同样的检查，对每个失败的路由打印一条警告，但不会让同步失败；使用 `--format json` 时结果位于 `"checks"` 下。

### GitHub 跳转路径

优先走 CLI，只有在绑定或安装缺失时再跳浏览器：

```sh
d1v github status
d1v github bind
d1v github installations
d1v github repos --installation-id 123456
```

如果 GitHub App 安装或 OAuth 绑定还没完成，`d1v github bind` 会打开正确的页面，包括需要时跳到 `https://d1v.ai/setting?tab=github`。

### 数据库与迁移最小 Smoke 清单

登录并拿到项目 id 后，可以按这条最短路径验证数据库链路：

```sh
d1v db token issue <project_id> --scopes db:read,migrate
d1v db schema <project_id>
d1v db rows list <project_id> --schema public --table your_table
d1v db migrate plan <project_id> --sql 'CREATE TABLE IF NOT EXISTS smoke_cli(id serial primary key);'
```

后续常用命令：

```sh
d1v db migrate validate <plan_id>
d1v db migrate approve <plan_id>
d1v db migrate auto-review <approval_id>
```

## 开发

### 前置要求

- [Rust](https://www.rust-lang.org/)（稳定版 1.95+）
- [Task](https://taskfile.dev/)（可选）

### 构建

```sh
cargo build
```

### 测试

```sh
cargo test
```

### 运行

```sh
cargo run
```

### 安装

```sh
cargo install --path d1v-cli
```

## 调试

### 环境信息

检查版本、配置路径和 Token 状态：

```sh
d1v debug
```

### 日志

日志按天写入 `~/.d1v/d1v.YYYY-MM-DD.log`，保留最近 7 天。

使用 `-v` 提高 stderr 日志详细程度（`-v` info，`-vv` debug，`-vvv` trace）：

```sh
d1v -vv auth login
```

未使用 `-v` 时也支持 `RUST_LOG`：

```sh
RUST_LOG=debug d1v auth login
```

写入日志到指定文件：

```sh
d1v --log-file trace.log auth login
```

### HTTP 录制

将 HTTP 流量保存为 JSON 文件以供排查。

启用 `record` 特性：

```sh
cargo install --path d1v-cli --features record
```

运行并录制：

```sh
d1v --record trace.json auth login
```

启用 `record` 特性后可用的配置项：

| 键               | 描述             |
| ---------------- | ---------------- |
| `record.enabled` | 默认启用录制     |
| `record.dir`     | 录制文件保存目录 |
