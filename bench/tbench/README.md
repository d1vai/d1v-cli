# Terminal-Bench agent comparison

Runs the same Terminal-Bench 2.0 coding tasks through D1V, Claude Code, Codex,
OpenCode, and optionally pi. All agents use the same selected model, so Harbor's
task score compares the agent harnesses rather than different models.

This complements [`bench/agents`](../agents/README.md): that suite uses a scripted,
free model to measure startup, memory, request size, and robustness. This suite uses
a real model to measure task completion.

## Prerequisites

- Harbor with `terminal-bench@2.0` downloaded.
- A model endpoint with an OpenAI Chat Completions API.
- `D1V_TB_KEY` for that endpoint. The key is written only to the temporary task
  container and its Harbor provider configuration.
- Linux builds of `d1vd` and `d1v-run` matching the task containers' architecture.

Build the two Linux binaries on Linux, or in an equivalent Linux build environment:

```bash
cargo build --release -p d1v-daemon
cargo build --release --manifest-path bench/tbench/d1v-run/Cargo.toml

mkdir -p /tmp/d1v-tb-bin
cp target/release/d1vd /tmp/d1v-tb-bin/
cp bench/tbench/d1v-run/target/release/d1v-run /tmp/d1v-tb-bin/
```

Download the dataset and verify the expected Harbor agents are available:

```bash
harbor download terminal-bench@2.0
harbor agents list
```

## Run

Run the default smoke matrix (10 tasks, 4 trials per task, 2 models):

```bash
export D1V_TB_BIN=/tmp/d1v-tb-bin
export D1V_TB_KEY='<model-api-key>'
export D1V_TB_URL='https://pai.d1v.ai/v1'  # optional; this is the default

bench/tbench/run_smoke.sh /path/to/terminal-bench-2.0 /tmp/d1v-tbench
```

Limit the run while validating the setup:

```bash
bench/tbench/run_smoke.sh /path/to/terminal-bench-2.0 /tmp/d1v-tbench \
  'd1vd codex' 'qwen/qwen4-35b-a3b'
```

The optional third argument is a space-separated agent list. Supported names are
`d1vd`, `claude`, `codex`, `opencode`, and `pi`. The optional fourth argument is a
space-separated model list. `run_smoke.sh` uses four concurrent trials and runs one
agent/model job at a time. A finished job is skipped when it is rerun with the same
output directory.

For a one-off D1V task, Harbor can load the adapter directly:

```bash
export PYTHONPATH="$PWD/bench/tbench${PYTHONPATH:+:$PYTHONPATH}"
harbor run -d terminal-bench@2.0 \
  --agent d1vd_agent:D1vd \
  -m qwen/qwen4-35b-a3b \
  -i fix-git -n 1
```

## What is recorded

Each job is a separate directory below the output directory. Harbor records the
task scores and trial state; the D1V adapter additionally saves:

- `d1vd.log`: daemon startup and runtime diagnostics
- `d1v-run.log`: adapter/client status
- `events.jsonl`: every D1V session event for the task
- token usage and tool-call counts in the Harbor context metadata

Compare pass rate first, then token usage and elapsed time at the same task, model,
and trial count. The default smoke set is intended for a quick directional signal;
use the complete Terminal-Bench dataset for a publishable score.

## Caveats

- `D1V_TB_KEY` must be able to call each selected model.
- The D1V binaries must match the container architecture; macOS app binaries do not
  run in Terminal-Bench Linux containers.
- A model with a provider prefix such as `pai/example/model` is sent to D1V as
  `example/model`; ordinary model identifiers containing slashes are unchanged.
- Agent or model authentication failures can produce valid Harbor trials with failed
  task scores. Check each job's agent logs before comparing agents.
- Real-model latency and task success are nondeterministic. Record Harbor and agent
  versions and use repeated trials on the same machine.
