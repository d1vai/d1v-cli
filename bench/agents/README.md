# Agent benchmark

Compares the D1V daemon (`d1vd`) with Claude Code, Codex, pi and OpenCode on one
machine, against a scripted local model instead of a real one. A run costs nothing and
measures only the agent: how fast it starts and answers, how much it sends per request,
and how much memory it uses.

```bash
python3 bench/agents/run.py                                  # every agent found, 5 runs
python3 bench/agents/run.py --agents d1vd,claude --runs 10 --scenarios tool
python3 bench/agents/run.py --d1vd target/release/d1vd --out /tmp/agent-bench
```

Python 3.9+, standard library only. Agents that are not installed are skipped. WorkBuddy
has no command-line agent, so it is not part of this benchmark.

## How it works

- `mock_model.py` serves OpenAI Chat Completions (d1vd, pi, OpenCode), OpenAI Responses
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
