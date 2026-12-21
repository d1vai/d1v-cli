# Agent robustness

What happens to a coding agent when things go wrong: you stop it while a command runs,
its process is killed, two sessions work in one folder. `robust.py` runs each case
against the scripted local model (`mock_model.py`), so it costs nothing, needs no keys and
gives the same answer every time. Every agent runs with a throwaway `HOME` and config.

```bash
python3 bench/agents/robust.py                                   # everything found, ~1 minute
python3 bench/agents/robust.py --agents d1vd,pi --scenarios orphans
python3 bench/agents/robust.py --d1vd target/release/d1vd --out /tmp/robust
```

Python 3.9+, standard library only. Writes `<out>/robust-report.md` (table and kill -9
timeline) and `<out>/robust-results.json` (every row, process trees, versions, machine).
Only processes the script started are signalled, by PID or by process group it created,
never by name; survivors are killed by exact PID and temp folders are removed.

## Result

Measured on an Apple M4, 24 GB, macOS 27: d1vd 0.1.55, Claude Code 2.1.353, Codex 0.167.0,
pi 0.79.10, OpenCode 2.5.1.

| Scenario | d1vd | Claude Code | Codex | pi | OpenCode |
|---|---|---|---|---|---|
| 1. Orphan process after the product's own stop | PASS | PASS | PASS | **FAIL** | PASS |
| 1b. Orphan after archiving the session | PASS | n/a | n/a | n/a | n/a |
| 1c. Orphan after signalling only the agent's PID | n/a | PASS | PASS | **FAIL** | PASS |
| 2. `kill -9` of the agent during a command | PASS | n/a | n/a | n/a | n/a |
| 3. Two sessions write one file: the second is refused, holder named | PASS | n/a | n/a | n/a | n/a |

PASS: nothing left behind, state recovered, second write refused. n/a: no equivalent
exists to test, or it was not measured (reasons below). Nothing was skipped: all five agents
could be driven against the mock model.

### 1. Orphans

The model runs `sh -c 'sleep N & wait'`, a shell with a grandchild, with a unique `N` per run.
The agent is stopped the way a user stops it. Three seconds after the last signal, any live
process whose command line holds `sleep N` is an orphan.

- CLIs, row 1: Ctrl+C in a terminal, meaning SIGINT then SIGTERM to the agent's process group.
- CLIs, row 1c: the same two signals to the agent's PID alone, as a supervisor or `kill <pid>` does.
- d1vd: `sessions.interrupt` (the Stop button), and `sessions.archive`.

| Agent | Result | What was seen |
|---|---|---|
| d1vd | PASS, PASS | All 5 tool processes sit in one task process group; interrupt and archive end the group, the call is recorded as `interrupted`, the task as `stopped`. |
| Claude Code | PASS, PASS | Exits cleanly (0) on SIGINT; its tool processes run in their own group and are cleaned up. |
| Codex | PASS, PASS | Exits (1) on SIGINT; tool processes cleaned up. |
| OpenCode | PASS, PASS | Exits (130) on SIGINT; tool processes cleaned up. |
| pi | FAIL, FAIL | Dies at once on SIGINT (exit -2). Its tool shell and the `sleep` live in their own process group, so neither the group signal nor the exit reaches them: `sleep` keeps running with the shell as its parent. Reproduced every run. |

### 2. `kill -9` recovery (d1vd)

A session in `full_access` runs `sleep N` through the shell tool. The daemon is killed with
`kill -9` while it runs, restarted on the same home, and read back over RPC:

```
  0.06s  daemon A started; session created
  0.82s  model called shell `sleep 321`; events 1:message 2:turn_started 3:tool_call 4:tool_started; task running
  0.83s  kill -9 daemon A while the tool runs
  1.93s  tool processes still alive (the leader's parent is now init)
  1.97s  daemon B restarted on the same home
  3.47s  sessions.get -> state=interrupted
  3.47s  event 5 tool_result status=interrupted ("The tool call was interrupted after it was recorded...")
  3.56s  task state=running: daemon B adopted it; the 4 tool processes are alive
  4.08s  tasks.stop on the adopted task -> stopped; tool processes all gone
  4.19s  user sends "continue": turn completed, session idle
```

- The session is `interrupted`, not running and not lost; it does not resume by itself.
- Events 1 to 4 survive unchanged. The call that had started gets a closing `tool_result` with
  status `interrupted`, so the log has no dangling call.
- The command was not killed with the daemon (by design: a restart does not end a dev
  server). The new daemon adopts the task, it shows as `running`, and `tasks.stop` ends the
  whole group. A task whose process cannot be found after a restart is marked `lost`
  instead (covered by the `d1v-tasks` tests, not triggered here).
- A new message resumes the session.

The CLIs have no daemon to restart, so there is nothing to compare. This was not measured
for them.

### 3. Shared-file lease (d1vd)

Two sessions in one folder write the same file (the mock model scripts the `write` and
`read` calls). A session that changes a file holds a lease on it until it is archived (or
30 minutes pass); another session's write is refused with the holder named:

> Cannot change `<project>/shared-seq.txt`: session `ses_01a2993f...` is changing it right now.
> Work on another file, or try again after that session has finished with it.

| Case | Result |
|---|---|
| 3a. `ask` preset, both writes pending, approve A then B | A written; B refused, A named; file holds A's content |
| 3b. A wrote an existing file; B reads the new content, then writes | B refused, A named (only the lease can refuse it here) |
| 3c. Both write at the same moment (full access) | one wins, the other is refused with nothing overwritten; the refusing layer is the lease when the writes overlap, or the read-before-overwrite guard (`FS_STALE_VERSION`) when one finished first; either run is a pass |
| 3d. Holder archived | a new session's write succeeds |

What this does not show: the lease is taken after approval, not while an approval is
pending, so two sessions can both be waiting for a click; the second click is refused. The
timing in 3c is not controllable from outside, so it reports which layer refused instead of
forcing the lease. The CLIs were not measured: separate CLI processes have no shared lease.

## How to read it

- A pass means the check held in this run on this machine against the scripted model. It
  says nothing about how the agents behave in every situation (for instance a tool that
  daemonizes itself on purpose).
- Ctrl+C reaches every process in the terminal's foreground group. The evidence column of
  the report says how many tool processes shared the agent's group (0 for every CLI here),
  so the group signal alone would not have saved them; the agents that pass clean up their
  own tool processes.
- Only d1vd also covers `archive` and daemon-level recovery, because only d1vd has a
  session store and a task supervisor outside the agent process.
