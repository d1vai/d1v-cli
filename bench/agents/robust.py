"""Robustness comparison of coding agents (d1vd, Claude Code, Codex, pi, OpenCode).

Speed is in `run.py`; this file asks what happens when things go wrong, against the same
scripted local model (`mock_model.py`), so it costs nothing and needs no keys:

1. ORPHANS: the model runs `sh -c 'sleep N & wait'` (a shell with a grandchild; N is unique
   per run). The agent is then stopped the way a user stops it. Three seconds later any
   process that still runs `sleep N` is an orphan. Survivors are killed by exact PID.
   - stop with the product's own control: Ctrl+C in a terminal (SIGINT, then SIGTERM, to
     the agent's process group) for the CLIs, `sessions.interrupt` for d1vd;
   - archive the session (d1vd only);
   - signal only the agent's leader PID (CLIs only), as a supervisor or `kill <pid>` would.
2. KILL -9 RECOVERY (d1vd only): `kill -9` the daemon while a shell call runs, restart it
   on the same home and read the session back over RPC.
3. SHARED-FILE LEASE (d1vd only): two sessions in one folder write the same file; the
   second write must be refused with the holder named.

Everything runs with a throwaway HOME and config, never the user's. Only processes this
script started are signalled, always by PID or by the process group it created, never by
name.

    python3 bench/agents/robust.py                       # everything found
    python3 bench/agents/robust.py --agents d1vd,codex --scenarios orphans
    python3 bench/agents/robust.py --out /tmp/robust --d1vd target/release/d1vd

Results: `<out>/robust-report.md` and `<out>/robust-results.json`. Python 3.9+, stdlib only.
"""

from __future__ import annotations

import argparse
import atexit
import datetime as dt
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import mock_model  # noqa: E402
import run  # noqa: E402

PASS, FAIL, NA, SKIP = "PASS", "FAIL", "n/a", "SKIP"
SLEEP_BASE = 311
STARTUP_WAIT = 90  # seconds an agent may take to start the tool (cold CLIs are slow)
GRACE = 3.0  # seconds after the last stop signal before looking for orphans

# --------------------------------------------------------------------------------------
# Bookkeeping: everything this script starts, so nothing is left behind


class Owned:
    """Processes and folders this script created; `cleanup` removes only these."""

    def __init__(self) -> None:
        self.procs: list[subprocess.Popen] = []
        self.pids: set = set()  # grandchildren found by their unique sleep duration
        self.dirs: list[Path] = []
        self.server = None

    def popen(self, cmd, **kwargs) -> subprocess.Popen:
        proc = subprocess.Popen(cmd, **kwargs)
        self.procs.append(proc)
        return proc

    def cleanup(self) -> None:
        for proc in self.procs:
            group_kill(proc.pid)
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=5)
            except subprocess.SubprocessError:
                pass
        for pid, command in list(self.pids):
            kill_exact(pid, command)
        if self.server is not None:
            self.server.shutdown()
            self.server = None
        for path in self.dirs:
            shutil.rmtree(path, ignore_errors=True)
        self.procs, self.pids, self.dirs = [], set(), []


OWNED = Owned()
atexit.register(OWNED.cleanup)


def group_kill(pgid: int) -> None:
    """SIGKILL a process group this script created (the leader was started with
    start_new_session), if it still has members."""
    if any(entry["pgid"] == pgid for entry in ps_table()):
        try:
            os.killpg(pgid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass


def kill_exact(pid: int, expect: str) -> bool:
    """SIGKILL `pid` only while it is still the process we recorded (pid reuse guard)."""
    for entry in ps_table():
        if entry["pid"] == pid and entry["command"] == expect:
            try:
                os.kill(pid, signal.SIGKILL)
                return True
            except (ProcessLookupError, PermissionError):
                return False
    return False


# --------------------------------------------------------------------------------------
# Process table


def ps_table() -> list:
    out = subprocess.run(["ps", "-axo", "pid=,ppid=,pgid=,stat=,command="],
                         capture_output=True, text=True, timeout=10).stdout
    rows = []
    for line in out.splitlines():
        parts = line.split(None, 4)
        if len(parts) < 5:
            continue
        rows.append({"pid": int(parts[0]), "ppid": int(parts[1]), "pgid": int(parts[2]),
                     "stat": parts[3], "command": parts[4]})
    return rows


def sleepers(duration: int) -> list:
    """Every live process whose command line holds `sleep <duration>`: the wrapper shells
    and the sleep itself. Zombies are dead and do not count."""
    pattern = re.compile(rf"\bsleep {duration}\b")
    me = os.getpid()
    return [e for e in ps_table()
            if e["pid"] != me and not e["stat"].startswith("Z") and pattern.search(e["command"])]


_used_sleeps: set = set()


def next_sleep() -> int:
    """A sleep duration nobody else on the machine is using right now."""
    n = SLEEP_BASE
    while n in _used_sleeps or sleepers(n):
        n += 1
    _used_sleeps.add(n)
    return n


_SCRUB: list = []  # (long temp path, short stand-in) applied to everything shown


def short(command: str, width: int = 60) -> str:
    for old, new in _SCRUB:
        command = command.replace(old, new)
    return command if len(command) <= width else command[:width - 3] + "..."


def wait_until(predicate, timeout: float, interval: float = 0.05):
    deadline = time.time() + timeout
    while time.time() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(interval)
    return predicate()


def reap_survivors(survivors: list) -> list:
    """Kill orphans by exact PID; returns what was killed."""
    killed = []
    for entry in survivors:
        if kill_exact(entry["pid"], entry["command"]):
            killed.append(entry["pid"])
    return killed


def describe_orphans(survivors: list) -> str:
    leaf = [e for e in survivors if e["command"].startswith(("sleep ", "/bin/sleep "))]
    return ", ".join(f"pid {e['pid']} `{short(e['command'], 40)}` (ppid {e['ppid']})"
                     for e in (leaf or survivors)[:3])


# --------------------------------------------------------------------------------------
# Scenario 1 for CLI agents


def orphans_cli(agent, home: Path, project: Path, base_url: str, mode: str, logs: Path) -> dict:
    """Run the agent on the `tool` script with a sleeping grandchild, stop it, look."""
    duration = next_sleep()
    command = f"sh -c 'sleep {duration} & wait'"
    run.reset(base_url, "tool", command)
    cmd, env = agent.command(home, base_url, run.PROMPTS["tool"])
    log = open(logs / f"orphans-{agent.name}-{mode}.log", "wb")
    proc = OWNED.popen(cmd, cwd=project, env=env, stdin=subprocess.DEVNULL, stdout=log,
                       stderr=subprocess.STDOUT, start_new_session=True)
    result = {"duration": duration, "agent_pid": proc.pid, "mode": mode}
    try:
        started = wait_until(lambda: sleepers(duration) or proc.poll() is not None,
                             STARTUP_WAIT, 0.1)
        if proc.poll() is not None and not sleepers(duration):
            return dict(result, status=SKIP, evidence=(
                f"agent exited ({proc.returncode}) before it ran the tool; see "
                f"logs/orphans-{agent.name}-{mode}.log"))
        if not started:
            return dict(result, status=SKIP, evidence=f"tool did not start in {STARTUP_WAIT}s")
        time.sleep(0.5)  # let the whole tree appear
        recorded = sleepers(duration)
        for entry in recorded:
            OWNED.pids.add((entry["pid"], entry["command"]))
        in_group = sum(1 for e in recorded if e["pgid"] == proc.pid)
        result["tree"] = [{"pid": e["pid"], "ppid": e["ppid"], "pgid": e["pgid"],
                           "command": short(e["command"], 80)} for e in recorded]
        target = (lambda sig: os.killpg(proc.pid, sig)) if mode == "group" else \
            (lambda sig: os.kill(proc.pid, sig))
        signals = []
        target(signal.SIGINT)
        signals.append("SIGINT")
        last = time.time()
        if not wait_until(lambda: proc.poll() is not None, 1.5):
            target(signal.SIGTERM)
            signals.append("SIGTERM")
            last = time.time()
            wait_until(lambda: proc.poll() is not None, 2.0)
        agent_gone = proc.poll() is not None
        time.sleep(max(0.0, GRACE - (time.time() - last)))
        survivors = sleepers(duration)
        killed = reap_survivors(survivors)
        result.update(signals="+".join(signals), agent_exited=agent_gone,
                      agent_exit=proc.returncode, survivors=[
                          {"pid": e["pid"], "ppid": e["ppid"], "command": short(e["command"], 80)}
                          for e in survivors], killed_pids=killed,
                      tool_procs=len(recorded), in_agent_group=in_group)
        where = (f"{in_group}/{len(recorded)} tool processes shared the agent's process group"
                 if mode == "group" else "")
        exit_text = (f"agent exited ({proc.returncode}) after {result['signals']}"
                     if agent_gone else f"agent still running after {result['signals']}")
        if survivors:
            result["status"] = FAIL
            result["evidence"] = (f"ORPHAN {describe_orphans(survivors)} alive {GRACE:.0f}s after "
                                  f"stop; {exit_text}; tool processes in the agent's process group: "
                                  f"{in_group}/{len(recorded)}; killed by pid {killed}")
        else:
            result["status"] = PASS
            result["evidence"] = (f"no process left {GRACE:.0f}s after stop ({len(recorded)} "
                                  f"tool processes); {exit_text}" + (f"; {where}" if where else ""))
        return result
    finally:
        # Anything still ours: the agent's group, then recorded grandchildren.
        for entry in sleepers(duration):
            kill_exact(entry["pid"], entry["command"])
        group_kill(proc.pid)
        log.close()


# --------------------------------------------------------------------------------------
# d1vd driven over RPC


class Daemon:
    """One d1vd on its own home, started and killed by this script."""

    def __init__(self, binary: str, work: Path, base_url: str, label: str) -> None:
        self.binary = binary
        self.home = work / f"h-{label}"
        self.home.mkdir(parents=True, exist_ok=True)
        run.D1vd(binary).prepare(self.home, base_url)
        self.env = run.base_env(self.home)
        self.env.update(D1V_LOCAL_HOME=str(self.home / "d1v-local"), D1V_LOCAL_MODEL=run.MODEL,
                        RUST_LOG="warn")
        self.endpoint = subprocess.run([binary, "--print-endpoint"], env=self.env,
                                       capture_output=True, text=True).stdout.strip()
        self.proc = None
        self.client = None
        self.log = None

    def start(self, logs: Path, name: str) -> "Daemon":
        self.log = open(logs / f"{name}.log", "ab")
        self.proc = OWNED.popen([self.binary], env=self.env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=self.log,
                                start_new_session=True)
        self.client = run.RpcClient.connect(self.endpoint, deadline=time.time() + 30)
        return self

    def kill9(self) -> None:
        os.kill(self.proc.pid, signal.SIGKILL)
        self.proc.wait(timeout=10)
        try:
            self.client.close()
        except OSError:
            pass

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        if self.client is not None:
            try:
                self.client.close()
            except OSError:
                pass
        if self.log is not None:
            self.log.close()

    # RPC helpers
    def call(self, method: str, params: dict) -> dict:
        return self.client.call(method, params)

    def create(self, cwd: Path, preset: str = "full_access") -> str:
        return self.call("sessions.create", {"cwd": str(cwd), "provider": "bench",
                                             "model": run.MODEL, "preset": preset})["id"]

    def send(self, sid: str, text: str) -> None:
        self.call("sessions.send", {"session_id": sid, "text": text})

    def events(self, sid: str) -> list:
        return self.call("events.list", {"session_id": sid, "after_seq": 0, "limit": 0})["events"]

    def state(self, sid: str) -> str:
        return self.call("sessions.get", {"session_id": sid})["session"]["state"]

    def tasks(self, sid: str) -> list:
        return self.call("tasks.list", {"session_id": sid, "include_finished": True})["tasks"]


def has(events: list, kind: str, **match):
    for event in events:
        if event.get("type") == kind and all(event.get(k) == v for k, v in match.items()):
            return event
    return None


def orphans_d1vd(binary: str, work: Path, project: Path, base_url: str, logs: Path) -> list:
    """sessions.interrupt and sessions.archive on a session whose shell call has a grandchild."""
    results = []
    daemon = Daemon(binary, work, base_url, "orph").start(logs, "d1vd-orphans")
    try:
        for how in ("interrupt", "archive"):
            duration = next_sleep()
            run.reset(base_url, "tool", f"sh -c 'sleep {duration} & wait'")
            sid = daemon.create(project)
            daemon.send(sid, f"run the tool ({how})")
            found = wait_until(lambda: sleepers(duration), 30, 0.05)
            row = {"scenario": "orphans", "variant": how, "agent": "d1vd", "duration": duration}
            if not found:
                row.update(status=SKIP, evidence="the shell call never started")
                results.append(row)
                continue
            time.sleep(0.5)
            recorded = sleepers(duration)
            for entry in recorded:
                OWNED.pids.add((entry["pid"], entry["command"]))
            tasks = daemon.tasks(sid)
            if how == "interrupt":
                reply = daemon.call("sessions.interrupt", {"session_id": sid})
                rpc = f"sessions.interrupt -> {json.dumps(reply)}"
            else:
                reply = daemon.call("sessions.archive", {"session_id": sid})
                rpc = f"sessions.archive -> state {reply.get('state')}"
            time.sleep(GRACE)
            survivors = sleepers(duration)
            killed = reap_survivors(survivors)
            events = daemon.events(sid)
            tool_result = has(events, "tool_result")
            finished = has(events, "turn_finished")
            detail = (f"tool_result {tool_result and tool_result.get('status')}, turn "
                      f"{finished and finished.get('outcome')}, task "
                      f"{(daemon.tasks(sid) or [{}])[0].get('state')}")
            row.update(tool_procs=len(recorded), tasks_before=len(tasks), rpc=rpc,
                       survivors=[{"pid": e["pid"], "ppid": e["ppid"],
                                   "command": short(e["command"], 80)} for e in survivors],
                       killed_pids=killed)
            if survivors:
                row.update(status=FAIL, evidence=(
                    f"ORPHAN {describe_orphans(survivors)} alive {GRACE:.0f}s after {rpc}; "
                    f"killed by pid {killed}"))
            else:
                row.update(status=PASS, evidence=(
                    f"no process left {GRACE:.0f}s after {rpc} ({len(recorded)} tool processes "
                    f"in one task group); {detail}"))
            results.append(row)
    finally:
        daemon.stop()
    return results


# --------------------------------------------------------------------------------------
# Scenario 2: kill -9 the daemon during a tool call


def kill9_d1vd(binary: str, work: Path, project: Path, base_url: str, logs: Path) -> dict:
    duration = next_sleep()
    command = f"sleep {duration}"
    run.reset(base_url, "tool", command)
    timeline: list = []
    t0 = time.time()

    def note(text: str) -> None:
        timeline.append({"t": round(time.time() - t0, 2), "text": text})

    row = {"scenario": "kill9", "variant": "daemon kill -9 during a shell call", "agent": "d1vd",
           "duration": duration}
    daemon = Daemon(binary, work, base_url, "kill9").start(logs, "d1vd-kill9-a")
    second = None
    try:
        sid = daemon.create(project)
        note(f"daemon A started (pid {daemon.proc.pid}); session {sid[:12]} created, "
             f"preset full_access")
        daemon.send(sid, "run the long command")
        started = wait_until(lambda: has(daemon.events(sid), "tool_started")
                             and sleepers(duration), 30, 0.05)
        if not started:
            return dict(row, status=SKIP, timeline=timeline,
                        evidence="the shell call never started")
        time.sleep(0.5)
        before = daemon.events(sid)
        recorded = sleepers(duration)
        for entry in recorded:
            OWNED.pids.add((entry["pid"], entry["command"]))
        task = (daemon.tasks(sid) or [{}])[0]
        note(f"model called shell `{command}`; events so far: " +
             ", ".join(f"{e['seq']}:{e['type']}" for e in before) +
             f"; task {task.get('id', '?')[:13]} state={task.get('state')} pgid={task.get('pid')}")
        daemon.kill9()
        note(f"kill -9 daemon A (pid {daemon.proc.pid}) while the tool runs")
        time.sleep(1.0)
        left = sleepers(duration)
        note(f"{len(left)} tool process(es) still alive after the daemon died: " +
             ", ".join(f"pid {e['pid']} ppid {e['ppid']}" for e in left if e["command"].startswith("sleep")
                       or e["ppid"] == 1))
        second = Daemon(binary, work, base_url, "kill9").start(logs, "d1vd-kill9-b")
        note(f"daemon B restarted on the same home (pid {second.proc.pid})")
        time.sleep(1.5)
        session = second.call("sessions.get", {"session_id": sid})["session"]
        after = second.events(sid)
        note(f"sessions.get -> state={session['state']}, last_seq={session['last_seq']}")
        for event in after[len(before):]:
            if event["type"] == "tool_result":
                note(f"event {event['seq']} tool_result status={event['status']} "
                     f"(\"{short(event['output'], 70)}\")")
            else:
                note(f"event {event['seq']} {event['type']}")
        survived = [(e["seq"], e["type"]) for e in before] == \
                   [(e["seq"], e["type"]) for e in after[:len(before)]]
        call = has(after, "tool_call")
        result = has(after, "tool_result", call_id=call and call["call_id"])
        marked = bool(result) and result.get("status") == "interrupted"
        tasks = second.tasks(sid)
        task_after = tasks[0] if tasks else {}
        alive = sleepers(duration)
        note(f"task {task_after.get('id', '?')[:13]} state={task_after.get('state')} "
             f"(daemon B {'adopted it' if task_after.get('state') == 'running' else 'recorded it'});"
             f" {len(alive)} tool process(es) alive")
        reclaimed = False
        if task_after.get("state") == "running":
            stopped = second.call("tasks.stop", {"task_id": task_after["id"]})
            gone = wait_until(lambda: not sleepers(duration), 8, 0.1)
            reclaimed = bool(gone)
            note(f"tasks.stop on the adopted task -> state={stopped.get('state')}; "
                 f"tool processes {'all gone' if gone else 'STILL ALIVE'}")
        elif task_after.get("state") == "lost":
            reclaimed = True
            note("the task is marked lost (its process could not be found)")
        # The session is usable again when the user asks.
        run.reset(base_url, "text")
        second.send(sid, "continue")
        resumed = wait_until(lambda: has(second.events(sid), "turn_finished"
                                         ) and [e for e in second.events(sid)
                                                if e["type"] == "turn_finished"][-1].get(
                                             "outcome") == "completed", 30, 0.1)
        final_state = second.state(sid)
        note(f"user sends \"continue\": turn {'completed' if resumed else 'did not complete'}, "
             f"session state={final_state}")
        checks = {"state_interrupted": session["state"] == "interrupted",
                  "interrupted_call_marked": marked,
                  "earlier_events_survive": survived,
                  "child_reclaimed_or_lost": reclaimed,
                  "session_resumes": bool(resumed) and final_state == "idle"}
        row.update(timeline=timeline, checks=checks, session_state=session["state"],
                   task_state_after_restart=task_after.get("state"))
        failed = [name for name, ok in checks.items() if not ok]
        row["status"] = PASS if not failed else FAIL
        row["evidence"] = (
            f"state {session['state']}; interrupted call -> tool_result "
            f"{result and result.get('status')}; {len(before)} earlier events intact: {survived}; "
            f"child {task_after.get('state')} then {'stopped via RPC' if reclaimed else 'NOT reclaimed'}"
            f"; resumes on request: {bool(resumed)}" + (f"; FAILED: {failed}" if failed else ""))
        return row
    finally:
        for d in (second, daemon):
            if d is not None:
                d.stop()
        for entry in sleepers(duration):
            kill_exact(entry["pid"], entry["command"])


# --------------------------------------------------------------------------------------
# Scenario 3: write lease


def install_write_script() -> None:
    """Teach the mock two scenarios without touching the module on disk: "write" (any
    request that offers a `write` tool and has no tool result yet gets one write of
    `RECORD.command`, the path) and "readwrite" (a `read` of that path first, then the
    write, so the overwrite guard that demands a prior read is satisfied and only the
    lease can refuse). Each write is signed with the session's tag (`TAG-A` in its
    prompt)."""
    original = mock_model.plan_reply

    def plan_reply(api, body, info):
        scenario = mock_model.RECORD.snapshot()["scenario"]
        if scenario not in ("write", "readwrite"):
            return original(api, body, info)
        blob = json.dumps(body.get("messages") or body.get("input") or [])
        results = blob.count('"role": "tool"')
        names = {mock_model.tool_name(t) for t in body.get("tools") or []}
        path = mock_model.RECORD.command
        if scenario == "readwrite" and results == 0 and "read" in names:
            return "tool", {"name": "read", "args": {"path": path}}
        if results == (1 if scenario == "readwrite" else 0) and "write" in names:
            tag = (re.search(r"TAG-(\w)", blob) or [None, "?"])[1]
            return "tool", {"name": "write", "args": {
                "path": path, "content": f"written by session {tag}\n"}}
        return "text", None

    mock_model.plan_reply = plan_reply


def tool_outcome(events: list):
    """Status and output of the session's last finished tool call, once its turn is over
    (the write is the last call; a read may precede it)."""
    if not has(events, "turn_finished"):
        return None, None
    results = [e for e in events if e["type"] == "tool_result"]
    return (results[-1]["status"], results[-1]["output"]) if results else (None, None)


def lease_d1vd(binary: str, work: Path, project: Path, base_url: str, logs: Path) -> list:
    install_write_script()
    daemon = Daemon(binary, work, base_url, "lease").start(logs, "d1vd-lease")
    rows = []
    try:
        # (a) ask preset: both sessions wait for approval; approve A, then B.
        shared = str(Path(os.path.realpath(project)) / "shared-ask.txt")
        run.reset(base_url, "write", shared)
        a, b = daemon.create(project, "ask"), daemon.create(project, "ask")
        for sid in (a, b):  # a subscribed client is what the daemon asks; none means "deny"
            daemon.call("events.subscribe", {"session_id": sid})
        daemon.send(a, "TAG-A write the shared file")
        daemon.send(b, "TAG-B write the shared file")

        def approval(sid):
            event = has(daemon.events(sid), "approval_requested")
            return event and event["approval"]["id"]

        ids = {sid: wait_until(lambda s=sid: approval(s), 30, 0.05) for sid in (a, b)}
        row = {"scenario": "lease", "variant": "ask preset, approve A then B", "agent": "d1vd"}
        if not all(ids.values()):
            rows.append(dict(row, status=SKIP, evidence="the write never asked for approval "
                             "(preset ask did not prompt for a new file)"))
        else:
            t0 = time.time()
            daemon.call("approvals.respond", {"session_id": a, "approval_id": ids[a],
                                              "decision": "allow_once"})
            wait_until(lambda: tool_outcome(daemon.events(a))[0], 20)
            daemon.call("approvals.respond", {"session_id": b, "approval_id": ids[b],
                                              "decision": "allow_once"})
            wait_until(lambda: tool_outcome(daemon.events(b))[0], 20)
            status_a, out_a = tool_outcome(daemon.events(a))
            status_b, out_b = tool_outcome(daemon.events(b))
            content = Path(shared).read_text() if Path(shared).exists() else None
            named = bool(out_b) and a in out_b
            ok = status_a == "ok" and status_b == "error" and named and \
                content == "written by session A\n"
            rows.append(dict(row, status=PASS if ok else FAIL, a_status=status_a,
                             b_status=status_b, b_output=out_b, file_content=content,
                             evidence=(f"A (approved first) -> {status_a}; B (approved "
                                       f"{time.time() - t0:.1f}s later, also user-approved) -> "
                                       f"{status_b}: \"{short(out_b or '', 150)}\"; file holds "
                                       f"{content!r}")))

        real = Path(os.path.realpath(project))

        def finished(sid):
            return tool_outcome(daemon.events(sid))[0]

        # (b) full access, one after the other, on an existing file: A reads and writes;
        # B then reads the new content and writes. B passes the read-before-overwrite
        # guard, so only the lease can refuse it.
        seq = str(real / "shared-seq.txt")
        Path(seq).write_text("original\n")
        run.reset(base_url, "readwrite", seq)
        c, d = daemon.create(project), daemon.create(project)
        daemon.send(c, "TAG-C change the shared file")
        wait_until(lambda: finished(c), 30)
        daemon.send(d, "TAG-D change the shared file")
        wait_until(lambda: finished(d), 30)
        (status_c, out_c), (status_d, out_d) = tool_outcome(daemon.events(c)), \
            tool_outcome(daemon.events(d))
        content = Path(seq).read_text()
        named = bool(out_d) and c in out_d
        ok = status_c == "ok" and status_d == "error" and named and \
            content == "written by session C\n"
        rows.append({"scenario": "lease", "variant": "sequential on an existing file",
                     "agent": "d1vd", "status": PASS if ok else FAIL,
                     "b_output": out_d, "file_content": content,
                     "evidence": (f"C wrote -> {status_c}; D (read the new content, then wrote) "
                                  f"-> {status_d}: \"{short(out_d or '', 150)}\"; holder "
                                  f"named: {named}; file holds {content!r}")})

        # (c) full access, both at the same moment: whichever loses must be refused, by the
        # lease when the writes overlap, by the stale-version guard when one finished first.
        raced = str(real / "shared-race.txt")
        Path(raced).write_text("original\n")
        run.reset(base_url, "readwrite", raced)
        f, g = daemon.create(project), daemon.create(project)
        daemon.send(f, "TAG-F change the shared file")
        daemon.send(g, "TAG-G change the shared file")
        wait_until(lambda: finished(f) and finished(g), 30)
        res = {sid: tool_outcome(daemon.events(sid)) for sid in (f, g)}
        winners = [sid for sid, (status, _) in res.items() if status == "ok"]
        losers = [sid for sid, (status, _) in res.items() if status == "error"]
        content = Path(raced).read_text()
        row = {"scenario": "lease", "variant": "full access, two writes at once",
               "agent": "d1vd"}
        if len(winners) == 1 and len(losers) == 1:
            output = res[losers[0]][1]
            layer = ("lease, holder named" if winners[0] in output and "Cannot change" in output
                     else "stale-version guard" if "STALE" in output or "NOT_OBSERVED" in output
                     else "other")
            tag = "F" if winners[0] == f else "G"
            ok = layer != "other" and content == f"written by session {tag}\n"
            rows.append(dict(row, status=PASS if ok else FAIL, file_content=content,
                             loser_output=output, refused_by=layer,
                             evidence=(f"one write won ({tag}), the other was refused by the "
                                       f"{layer}: \"{short(output, 150)}\"; file holds "
                                       f"{content!r}, nothing overwritten")))
        else:
            rows.append(dict(row, status=FAIL, evidence=f"both or neither succeeded: {res}"))

        # (d) the lease ends with the holder: archive C and a new session may write.
        daemon.call("sessions.archive", {"session_id": c})
        run.reset(base_url, "readwrite", seq)
        e = daemon.create(project)
        daemon.send(e, "TAG-E change the shared file")
        wait_until(lambda: finished(e), 30)
        status_e, out_e = tool_outcome(daemon.events(e))
        rows.append({"scenario": "lease", "variant": "holder archived, new writer",
                     "agent": "d1vd", "status": PASS if status_e == "ok" else FAIL,
                     "evidence": f"after sessions.archive of the holder (C), a new session's "
                                 f"write -> {status_e}: \"{short(out_e or '', 80)}\""})
    finally:
        daemon.stop()
    return rows


# --------------------------------------------------------------------------------------
# Report


def versions_of(agents: dict, d1vd_path: str) -> dict:
    out = {}
    for name, agent in agents.items():
        try:
            out[name] = agent.version()
        except Exception as error:  # noqa: BLE001
            out[name] = f"? ({error})"
    return out


NA_REASON = {
    "kill9": "no daemon to kill: the CLI is the agent process, so there is nothing to restart "
             "and read back (not measured)",
    "lease": "separate CLI processes share no write lease; two of them editing one file do "
             "not coordinate (not measured)",
    "archive": "no archive control: a CLI is stopped by signalling it",
    "pid": "the daemon stops tool tasks through RPC; signalling the daemon itself is the "
           "kill -9 scenario",
}

ROWS = [  # (key, scenario, variant, title)
    ("orph_stop", "orphans", "stop", "1. Orphans after the product's own stop "
     "(CLIs: Ctrl+C = SIGINT, SIGTERM to the process group; d1vd: sessions.interrupt)"),
    ("orph_archive", "orphans", "archive", "1b. Orphans after archiving the session (d1vd only)"),
    ("orph_pid", "orphans", "pid", "1c. Orphans after signalling only the agent's PID "
     "(SIGINT, SIGTERM; CLIs only)"),
    ("kill9", "kill9", "", "2. kill -9 recovery (d1vd only)"),
    ("lease_ask", "lease", "ask", "3a. Shared-file lease: ask preset, approve A then B (d1vd only)"),
    ("lease_seq", "lease", "seq", "3b. Shared-file lease: B writes after A, on an existing "
     "file (d1vd only)"),
    ("lease_race", "lease", "race", "3c. Two writes at the same moment (d1vd only)"),
    ("lease_free", "lease", "free", "3d. Shared-file lease freed when the holder is archived "
     "(d1vd only)"),
]


def row_key(row: dict) -> str:
    variant = row.get("variant", "")
    if row["scenario"] == "orphans":
        return {"interrupt": "orph_stop", "group": "orph_stop", "archive": "orph_archive",
                "pid": "orph_pid"}[variant]
    if row["scenario"] == "kill9":
        return "kill9"
    return ("lease_ask" if variant.startswith("ask") else
            "lease_free" if variant.startswith(("holder", "free")) else
            "lease_seq" if variant.startswith("seq") else "lease_race")


def fill_na(results: list, agents: list, scenarios: list) -> list:
    have = {(row_key(r), r["agent"]) for r in results}
    out = list(results)
    wanted = {"orphans": ["orph_stop", "orph_archive", "orph_pid"], "kill9": ["kill9"],
              "lease": ["lease_ask", "lease_seq", "lease_race", "lease_free"]}
    for scenario in scenarios:
        for key in wanted[scenario]:
            for agent in agents:
                if (key, agent) in have:
                    continue
                if agent == "d1vd" and key == "orph_pid":
                    reason = NA_REASON["pid"]
                elif agent != "d1vd" and key == "orph_archive":
                    reason = NA_REASON["archive"]
                elif agent != "d1vd" and scenario in NA_REASON:
                    reason = NA_REASON[scenario]
                else:
                    continue
                spec = next(r for r in ROWS if r[0] == key)
                out.append({"scenario": spec[1], "variant": spec[2], "agent": agent,
                            "status": NA, "evidence": reason})
    return out


def render(results: list, versions: dict, d1vd_info: dict, agents: list, skipped: dict) -> str:
    lines = ["# Agent robustness (scripted local model)", "",
             f"- Date: {dt.datetime.now().isoformat(timespec='seconds')}",
             f"- Machine: {run.machine()}; Python {platform.python_version()}",
             "- Versions: " + ", ".join(f"{n} {v}" for n, v in versions.items()),
             f"- d1vd binary: {d1vd_info['path']} (sha256 {d1vd_info['sha256'][:12]})",
             "- Every agent ran with a throwaway HOME and config, against `mock_model.py`; "
             "approvals were off for the CLIs, `full_access` (or `ask` where stated) for d1vd.",
             ""]
    if skipped:
        lines += ["- Not run: " + "; ".join(f"{n}: {why}" for n, why in skipped.items()), ""]
    lines += ["## Summary", ""]
    header = "| Scenario | " + " | ".join(agents) + " |"
    lines += [header, "|---|" + "---|" * len(agents)]
    for key, _scenario, _variant, title in ROWS:
        cells = []
        present = False
        for agent in agents:
            row = next((r for r in results if row_key(r) == key and r["agent"] == agent), None)
            present = present or row is not None
            cells.append(row["status"] if row else "-")
        if present:
            lines.append(f"| {title} | " + " | ".join(cells) + " |")
    lines += ["", "PASS: no orphan / state recovered / second write refused. FAIL: the "
              "opposite. n/a: no equivalent to test (reason below). SKIP: the agent could "
              "not be driven in that scenario (reason below).", "", "## Evidence", "",
              "| Scenario | Agent | Result | Evidence |", "|---|---|---|---|"]
    for key, _scenario, _variant, title in ROWS:
        for agent in agents:
            row = next((r for r in results if row_key(r) == key and r["agent"] == agent), None)
            if row:
                evidence = row["evidence"].replace("|", "\\|").replace("\n", " ")
                lines.append(f"| {title.split(' (')[0]} | {agent} | {row['status']} | "
                             f"{evidence} |")
    kill = next((r for r in results if r["scenario"] == "kill9" and r["agent"] == "d1vd"), None)
    if kill and kill.get("timeline"):
        lines += ["", "## kill -9 timeline (d1vd)", "", "```"]
        lines += [f"{e['t']:6.2f}s  {e['text']}" for e in kill["timeline"]]
        lines += ["```"]
    lines += ["", "## Notes", "",
              "- A tool process counts as an orphan when any process whose command line holds "
              "that run's unique `sleep N` is still alive 3 seconds after the last stop signal "
              "(zombies do not count). Survivors were killed by exact PID, after checking the "
              "PID still had the recorded command.",
              "- Ctrl+C in a terminal signals the whole foreground process group, so an agent "
              "whose tool processes share its group is stopped by the terminal itself. The "
              "evidence column says how many tool processes shared the agent's group; row 1c "
              "signals the agent PID alone, which is what a supervisor or `kill <pid>` does and "
              "shows whether the agent cleans up its own children.",
              "- d1vd keeps tool processes running when the daemon itself dies (by design, "
              "so a daemon restart does not kill a user's dev server); the next daemon adopts "
              "them and `tasks.stop` ends them. Scenario 2 shows it.",
              "- The d1vd write lease is taken after approval, when the write is about to "
              "happen, and held until the holder is archived or 30 minutes pass; a "
              "pending approval does not hold it, so 3a approves A first. A second layer, "
              "the read-before-overwrite guard (stale version / not observed), also refuses "
              "a write over a file that changed since the session read it. When two writes "
              "truly overlap (3c) either layer may be the one that refuses the loser, which "
              "is why 3b makes the lease the only possible refuser: B reads A's new content "
              "first.",
              ""]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="Robustness comparison of coding agents.")
    parser.add_argument("--agents", default="d1vd,claude,codex,pi,opencode")
    parser.add_argument("--scenarios", default="orphans,kill9,lease")
    parser.add_argument("--d1vd", default=os.environ.get("D1VD_BIN", run.DEFAULT_D1VD))
    parser.add_argument("--out", default=None, help="results folder (default: a temp folder)")
    args = parser.parse_args()

    out = Path(args.out or tempfile.mkdtemp(prefix="agent-robust-")).resolve()
    out.mkdir(parents=True, exist_ok=True)
    logs = out / "logs"
    logs.mkdir(exist_ok=True)
    # Short path: Unix socket names are limited to ~100 bytes.
    work = Path(tempfile.mkdtemp(prefix="rb-")).resolve()
    OWNED.dirs.append(work)
    scenarios = [s.strip() for s in args.scenarios.split(",") if s.strip()]

    def stop_now(signum, _frame):
        OWNED.cleanup()
        sys.exit(128 + signum)

    signal.signal(signal.SIGINT, stop_now)
    signal.signal(signal.SIGTERM, stop_now)

    # Copy d1vd so an app update replacing the installed binary cannot change the run.
    d1vd_info = {"path": args.d1vd}
    binary = str(work / "d1vd")
    d1vd_ok = os.access(args.d1vd, os.X_OK)
    if d1vd_ok:
        shutil.copy2(args.d1vd, binary)
        d1vd_info["sha256"] = hashlib.sha256(Path(binary).read_bytes()).hexdigest()

    catalog = {"d1vd": run.D1vd(binary), "claude": run.ClaudeCode(), "codex": run.Codex(),
               "pi": run.Pi(), "opencode": run.OpenCode()}
    wanted = [n.strip() for n in args.agents.split(",") if n.strip()]
    skipped, active = {}, []
    for name in wanted:
        agent = catalog.get(name)
        if name == "d1vd" and not d1vd_ok:
            skipped[name] = f"{args.d1vd} is not executable"
        elif agent is None or not agent.available():
            skipped[name] = "not installed"
        else:
            active.append(name)
    versions = versions_of({n: catalog[n] for n in active}, args.d1vd)
    project = run.make_project(work)
    _SCRUB.extend([(str(project.resolve()), "<project>"), (str(project), "<project>"),
                   (str(work), "<tmp>"), (os.path.realpath(work), "<tmp>")])

    server = mock_model.serve(0)
    OWNED.server = server
    base_url = f"http://127.0.0.1:{server.server_address[1]}"
    results: list = []

    def record(row: dict) -> None:
        results.append(row)
        print(f"[{row['status']:4s}] {row['scenario']}/{row.get('variant', '')} "
              f"{row['agent']}: {row['evidence'][:150]}", flush=True)

    try:
        if "orphans" in scenarios:
            for name in active:
                if name == "d1vd":
                    for row in orphans_d1vd(binary, work, project, base_url, logs):
                        record(row)
                    continue
                agent = catalog[name]
                home = work / "homes" / name
                home.mkdir(parents=True, exist_ok=True)
                agent.prepare(home, base_url)
                for mode in ("group", "pid"):
                    row = orphans_cli(agent, home, project, base_url, mode, logs)
                    row.update(scenario="orphans", agent=name,
                               variant="group" if mode == "group" else "pid")
                    record(row)
        if "kill9" in scenarios and "d1vd" in active:
            record(kill9_d1vd(binary, work, project, base_url, logs))
        if "lease" in scenarios and "d1vd" in active:
            for row in lease_d1vd(binary, work, project, base_url, logs):
                record(row)
    finally:
        pass  # OWNED.cleanup() below (and at exit) removes everything we started

    results = fill_na(results, active, scenarios)
    text = render(results, versions, d1vd_info, active, skipped)
    (out / "robust-report.md").write_text(text)
    (out / "robust-results.json").write_text(json.dumps({
        "date": dt.datetime.now().isoformat(timespec="seconds"), "machine": run.machine(),
        "python": platform.python_version(), "versions": versions, "d1vd": d1vd_info,
        "skipped": skipped, "results": results},
        indent=2))
    OWNED.cleanup()
    leftovers = [d for d in sorted(_used_sleeps) if sleepers(d)]
    if leftovers:
        print(f"WARNING: processes with sleep {leftovers} still alive after cleanup")
    print()
    print(text)
    print(f"results: {out}/robust-report.md, {out}/robust-results.json")


if __name__ == "__main__":
    main()
