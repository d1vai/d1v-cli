# Resource baseline

`resource_bench.py` measures what the D1V daemon (`d1vd`) costs in memory and CPU, and how it
copes with a very long session, against the scripted model of `mock_model.py`. It
imports `run.py` and `mock_model.py` read-only. Python 3.9, standard library only,
macOS (`footprint`, `top`, `ps`).

```bash
python3 bench/agents/resource_bench.py                  # full run: idle 120 s, load, big session of 50,000 events
python3 bench/agents/resource_bench.py --phases idle,load --idle-seconds 15 --events 700     # smoke
python3 bench/agents/resource_bench.py --phases big --agents d1vd,pi --events 50000           # one phase, some agents
```

Options: `--d1vd PATH`, `--phases idle,load,big`, `--agents d1vd,pi,claude,codex,opencode`
(big phase), `--idle-seconds`, `--settle`, `--sessions`, `--tasks-per-session`, `--events`,
`--resume-timeout`, `--out`, `--keep-work`. Results: `<out>/resource-report.md` and
`<out>/resource-results.json`.

## What each phase does

- **Idle**: a fresh daemon on a throwaway `D1V_LOCAL_HOME`, no client connected, settled
  for `--settle` seconds. Footprint (`footprint -p`) at the start and end of the window
  (and every 5 s), CPU time from `ps -o cputime` (10 ms resolution) for the average CPU %,
  and `top -stats idlew` for wakeups over the whole window.
- **Load**: 10 sessions created through RPC and subscribed, then two rounds of one message
  per session. The mock model answers each with a `shell` call with
  `run_in_background: true` and `sleep 600` (the script swaps the mock's reply planner
  for one that looks at the *last* message, so a session that already ran a tool is asked
  for another), giving 20 live tasks, verified with `tasks.list`. Footprint and tree RSS
  after every stage. Cleanup: `tasks.stop_session` for each session, then the daemon is
  stopped; anything still alive that the script saw (same pid and command line) is killed.
- **Big session**: `--events` events (default 50,000) = `events // 7` turns.
  - d1vd: the session is created by RPC, the daemon is stopped, the events are inserted
    into its SQLite store with python `sqlite3` (the rows `EncodedEvent` writes: message,
    turn_started, tool_call, tool_started, tool_result, assistant_text, turn_finished), the
    daemon is started again and read the way the app does: `sessions.list`, `sessions.get`,
    `events.list` (a page), `events.subscribe` with `tail: 200`, `events.subscribe` for the
    whole log, the whole log by `events.list` pages; then `sessions.send` and the time to
    the first model request that offers tools. Peak = highest footprint (polled) and RSS.
  - claude, codex, pi: the same conversation (same number of turns, 4 messages each) is
    written in their own session format (`~/.claude/projects/...jsonl`,
    `$CODEX_HOME/sessions/.../rollout-*.jsonl`, pi's `--session` JSONL), copied from the
    records each CLI writes itself, and resumed with `claude --resume`, `codex exec resume`
    or `pi --session`. A number is reported only when the first model request carries at
    least 90% of the history messages; otherwise the agent is shown as skipped.
  - opencode: skipped. Its sessions are rows in SQLite with a schema this script does not
    reproduce.

## Caveats

- 50,000 events is far beyond any model's context window; agents that compact will send
  a different first request (the check above flags that instead of timing it).
- d1vd's "first request" starts at `sessions.send` on a running daemon; the CLI agents
  include process start-up. d1vd's own start-up with the big store is `startup_s` in the JSON.
- The app's own `events.subscribe` without `tail` is refused by the daemon for a session
  with more than about 4,000 events (the connection is closed when 4,096 frames are
  queued, `hub.rs` `QUEUE_CAPACITY`); the report says so instead of failing.
- Memory for the other agents is process-tree RSS, d1vd's is footprint (RSS is also given).
- Run on an otherwise quiet machine; a build or notarization running in parallel makes
  the timings noisy.
