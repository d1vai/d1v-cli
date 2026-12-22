# 为 d1v-cli 做贡献

感谢参与。问题反馈、文档修正和 PR 都欢迎。

## 开始之前

- **报告问题：** 在 [Issues](https://github.com/d1vai/d1v-cli/issues) 里写明系统、`d1v --version`
  的输出、你运行了什么、发生了什么。守护进程日志在数据目录的 `logs/d1vd.log`；请去掉 API key
  等敏感信息。
- **较大的改动：** 先开一个 issue 讨论方案，再动手写代码。

## 环境准备

需要 Rust 1.95 或更高版本，[Task](https://taskfile.dev/) 可选。

```sh
git clone https://github.com/d1vai/d1v-cli
cd d1v-cli
cargo build
cargo run -p d1v-cli -- --help
```

工作区结构和每个 crate 遵守的规则见
[docs/local-daemon/ARCHITECTURE.md](docs/local-daemon/ARCHITECTURE.md)，构建和调试说明见
[命令参考](docs/commands.zh-Hans.md#开发)。

## 提交 PR 之前

```sh
cargo fmt --all
cargo test --workspace
```

- 一个 PR 只做一件事，不夹带无关的重构。
- 测试不依赖网络，也不连真实模型。测试写在被改代码的旁边。
- 改了命令、参数或输出，请在同一个 PR 里更新 README 或
  [docs/commands.zh-Hans.md](docs/commands.zh-Hans.md)。机器可读的输出（`--format json`）
  必须保持稳定。
- 不要提交密钥、构建产物、录制文件或本地缓存。
- 较大的改动，请按 [AGENTS.md](AGENTS.md) 的要求，在 [PLAN.md](PLAN.md) 里写明目标、跑过的
  检查和结果。在这个仓库里工作的编程 Agent 也遵守 AGENTS.md。

## PR 说明

- 写清楚改动前后用户看到的区别，以及你是怎么验证的。
- CI 会跑格式检查、测试和构建。只改 Markdown 文件的 PR 不跑 CI。
- 提交贡献即表示你同意以 [MIT 许可证](LICENSE)发布这部分内容。

## 联系我们

有问题可以在 [Issues](https://github.com/d1vai/d1v-cli/issues)、[X](https://x.com/d1v_lab)，
或 [README](README.zh-Hans.md#社群) 里的微信群里问。
