# Contributing to d1v-cli

Thanks for helping. Bug reports, docs fixes and pull requests are all welcome.

## Before you start

- **Bugs:** open an [issue](https://github.com/d1vai/d1v-cli/issues) with your OS, the output
  of `d1v --version`, what you ran and what happened. The daemon log is `logs/d1vd.log` in the
  daemon's data folder; leave out API keys and other secrets.
- **Larger changes:** open an issue first, so we can agree on the approach before you write
  the code.

## Set up

You need Rust 1.95 or later. [Task](https://taskfile.dev/) is optional.

```sh
git clone https://github.com/d1vai/d1v-cli
cd d1v-cli
cargo build
cargo run -p d1v-cli -- --help
```

The workspace layout and the rules each crate follows are in
[docs/local-daemon/ARCHITECTURE.md](docs/local-daemon/ARCHITECTURE.md). Build and debugging
notes are in the [command reference](docs/commands.md#development).

## Before you open a pull request

```sh
cargo fmt --all
cargo test --workspace
```

- Keep the diff focused on one change, and avoid unrelated refactors.
- Tests run without network access or a real model. Add tests next to the code you change.
- If you change a command, a flag or its output, update the README or
  [docs/commands.md](docs/commands.md) in the same pull request. Machine-readable output
  (`--format json`) must stay stable.
- Never commit secrets, build output, recordings or local caches.
- For a non-trivial change, record the goal, the checks you ran and their results in
  [PLAN.md](PLAN.md), as [AGENTS.md](AGENTS.md) describes. AGENTS.md is also what coding
  agents working in this repository follow.

## Pull requests

- Describe what a user sees before and after the change, and how you checked it.
- CI runs formatting, tests and builds. A pull request that only changes Markdown files
  skips CI.
- By contributing you agree that your work is released under the [MIT License](LICENSE).

## Talk to us

Questions are welcome in [issues](https://github.com/d1vai/d1v-cli/issues), on
[X](https://x.com/d1v_lab), or in the WeChat group linked in the [README](README.md#community).
