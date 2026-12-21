# Benchmark results, 2026-12-22

Machine: Apple M4, 24 GB, macOS 27.2.1. Quiet machine, one benchmark at a time. Agent
versions: d1vd 0.1.55 (the notarized build installed in D1V.app 2.0.2, commit 4d20941),
Claude Code 2.1.353, Codex 0.167.0, pi 0.79.10, OpenCode 2.5.1, CodeBuddy 2.191.3.
Method and caveats: `bench/agents/README.md`, `RESOURCE.md`, `ROBUST.md`,
`bench/desktop/README.md`. Re-run with the commands in those files.

## Agents against a scripted local model (`bench/agents/run.py`, 5 runs, medians)

| Agent | Answer a question | Run one tool | First loop request | Tools | Peak memory |
|---|---|---|---|---|---|
| d1vd | 20 ms (running daemon: 2 ms) | 47 ms (28 ms) | ~4.0k tokens | 11 | 14–17 MB |
| Claude Code | 247 ms | 232 ms | ~12.7k | 12 | 124–135 MB |
| Codex | 698 ms | 717 ms | ~9.6k | 10 | 126–134 MB |
| OpenCode | 972 ms | 1,142 ms | ~5.2k | 12 | 437–439 MB |
| pi | 2,590 ms* | 1,153 ms* | ~1.4k | 4 | 179–185 MB |
| CodeBuddy | 2,668 ms | 3,039 ms | ~25.8k | 23 | 607 MB |

Tokens are request bytes / 4. *pi measured 733 / 793 ms on an earlier quiet run the same
day; this run was noisy, so read pi as about 0.7–2.6 s. CodeBuddy is the stock CLI, not
WorkBuddy's lite bundle, and its first-request time is not stable.

Cold start of `--version` (10 runs): d1vd 7 ms, Codex native binary 16 ms, Claude Code
19 ms, CodeBuddy 58 ms, OpenCode 71 ms, Codex (Node launcher) 78 ms, pi 667 ms.

## Resource baseline (`resource_bench.py`)

- Idle d1vd, 120 s, no client: 4.0 MB footprint, 0.00% CPU, 11 threads.
- 10 sessions and 20 live background tasks: 10.0 MB footprint (+5.9 MB over idle);
  14 KB per idle session, 294 KB per task in the daemon (each task's own processes extra).
- 50,000-event session resumed with one message (same conversation in each format):
  d1vd 174 ms to the first request, 155 MB peak footprint; pi 1,129 ms, 395 MB; Claude Code
  1,028 ms, 249 MB; Codex 976 ms, 259 MB. The CLIs include process start-up, d1vd does not
  (daemon already running). All sent the whole history, with no compaction. OpenCode
  skipped (SQLite schema not reproduced).
- Finding: `events.subscribe` without `tail` is refused on sessions above about 4,000
  events (queue capacity 4,096 in `hub.rs`). The app must subscribe with `tail`.

## Robustness (`robust.py`)

| Check | d1vd | Claude Code | Codex | OpenCode | pi |
|---|---|---|---|---|---|
| No orphan process after stopping a command that spawned a grandchild | pass | pass | pass | pass | **fail** |
| `kill -9` of the agent while a tool runs, then restart | pass: session `interrupted`, events kept, task reclaimed, session continues | not applicable | not applicable | not applicable | not applicable |
| Two sessions writing one file: second refused, holder named | pass | no mechanism | no mechanism | no mechanism | no mechanism |

Only pi leaks the orphan; the other three CLIs also clean up. The `kill -9` and
shared-file rows were measured on d1vd only; "no mechanism" means the other agents have no
equivalent, not that they were tested and lost.

## Desktop apps (`bench/desktop/run.py`)

| App | Install size | Steady memory (footprint) | Processes | Idle CPU |
|---|---|---|---|---|
| D1V 2.0.2 | 26 MB | 109 MB (just launched, one window) | 2 | 1.9% |
| OpenCode 2.6.4 | 373 MB | 87 MB | 2 | 0.1% |
| Claude 19.39 | 736 MB | 1,853 MB | 20 | 5.9% |
| ChatGPT 26.1215 | 1,589 MB | 1,158 MB | 18 | 0.6% |
| WorkBuddy 5.13.2 | 1,030 MB | 1,675 MB | 12 | 7.8% |
| WorkBuddy AI 5.12.5 | 986 MB | 270 MB | 4 | 0.2% |

D1V cold launch to first window: 1,767 ms (one run). The other apps were already running
with their own history and uptime, so their cold launch was not measured and their memory
is a snapshot, not a like-for-like figure (ChatGPT read 3.0 GB earlier the same day).
Claude hosts the session that ran this benchmark; its 32 child processes (e.g. `claude`)
are excluded from its count.

## Not measured yet

Task completion (Terminal-Bench), session-switch latency and streaming smoothness in the
apps, energy use, and cold launch of Claude and ChatGPT (needs the user to allow quitting
them).
