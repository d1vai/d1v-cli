# Agent benchmark

Compares the D1V daemon (`d1vd`) with Claude Code, Codex, pi, OpenCode and CodeBuddy on one
machine, against a scripted local model instead of a real one. A run costs nothing and
measures only the agent: how fast it starts and answers, how much it sends per request,
and how much memory it uses.

```bash
python3 bench/agents/run.py                                  # every agent found, 5 runs
python3 bench/agents/run.py --agents d1vd,claude --runs 10 --scenarios tool
python3 bench/agents/run.py --d1vd target/release/d1vd --out /tmp/agent-bench
python3 bench/agents/run.py --startup-only                   # cold `--version` only, 10 runs
```

Python 3.9+, standard library only. Agents that are not installed are skipped.

CodeBuddy is the CLI that the WorkBuddy desktop app is built on (`codebuddy`, alias
`cbc`); WorkBuddy itself has no separate agent, so this is the closest comparable. See
"CodeBuddy" below for what is and is not comparable.

## How it works

- `mock_model.py` serves OpenAI Chat Completions (d1vd, pi, OpenCode, CodeBuddy), OpenAI Responses
  (Codex) and Anthropic Messages (Claude Code), streaming and not. It records every
  request and answers from a script.
- Every agent gets its own clean home (`HOME` and the agent's own config folder point
  into the results folder), so the user's settings, skills, MCP servers, keys and
  sessions are not used and not touched. Approvals are off for every agent
  (`--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`, the
  `full_access` preset, OpenCode `permission: allow`; pi has none).
- All agents work in the same small git project.
- One warm-up run per agent and scenario (first-run setup, caches), then `--runs`
  measured runs; the report shows medians.

Scenarios:

| Scenario | Prompt | Script |
|---|---|---|
| `text` | a one-line question | one text answer |
| `tool` | run `echo bench-ok` and report it | a call to the agent's shell tool, then a text answer once the result is back |

## CodeBuddy

CodeBuddy accepts custom OpenAI-compatible models from a `models.json` in its config
folder (`url` must be the full `.../v1/chat/completions` path). The benchmark writes one
that points at the mock, sets `CODEBUDDY_CONFIG_DIR` to a throwaway folder and passes a
dummy `CODEBUDDY_API_KEY`, so no login, account or Tencent backend is used and the user's
`~/.codebuddy` and `~/.workbuddy` are not read or written. The command is
`codebuddy -p <prompt> --model fake-model --dangerously-skip-permissions --output-format json`.
(`CODEBUDDY_BASE_URL` is not used: it only retargets the product's own endpoint.)

Comparable: request count, first-request size, system prompt, tool definitions (23 tools,
~75 KB) and peak memory of the process tree, all from the real CLI loop.

Not comparable or caveats:
- The agent is the stock CodeBuddy CLI (`dist/codebuddy.js` on Node). The WorkBuddy app
  runs the same CLI in its lite bundle (`CODEBUDDY_FORCE_LITE_WB_BUNDLE`), with different
  prompt and tools; its numbers would differ.
- Times include whatever CodeBuddy does before the first request (startup work, possible
  product-config fetches that the mock cannot answer); first-request time varied between
  3 s and 15 s on a busy machine. Run on a quiet machine and compare medians.
- With a real login the product models, system prompt variants and request headers can
  differ from a custom model.

## Startup only (`--startup-only`)

Not part of the default run. Starts `<agent> --version` cold (one warm-up, then the median
of `--runs`, default 10) for d1vd, Claude Code, Codex, the Codex native binary inside its
npm package, pi, OpenCode and CodeBuddy, and prints wall time and peak RSS (from `wait4`,
the process and the children it waited for). It needs no mock model, sends no request and
needs no login; `--out` also writes `startup.md` and `startup.json`. This measures the
launcher and runtime start, not a first prompt.

## What is measured

| Column | Meaning |
|---|---|
| Total ms | Launch to finished answer (process exit; for d1vd, `turn_finished`). |
| First request ms | Launch to the first request of the agent loop. |
| Loop + side requests | Requests that offer tools (the agent loop), and the others (titles, summaries). |
| Main request bytes | Size of the first loop request; ~tokens is bytes / 4. This is the fixed cost every request pays. |
| System chars, Tools, Tool defs bytes | What makes up that fixed cost. |
| Peak memory | Highest RSS summed over the agent's process tree, sampled every 10 ms. |

`d1vd` is a daemon. Its cold row starts the daemon, connects, creates a session and sends
the message, like the app's first message after launch. `d1vd (warm)` is a second
session on the running daemon, which is what every later message in the app costs.

## Reading the results

- The model answers instantly, so times are pure agent overhead. With a real model,
  add the model's own latency to every request.
- Request sizes are what a real model would be billed for before any answer, on every
  step of the loop.
- Peak memory is sampled; very short runs can miss a brief peak.
- Results land in `<out>/results.json` (every run, with each agent's tool names) and
  `<out>/report.md` (medians), with the versions and the machine.
