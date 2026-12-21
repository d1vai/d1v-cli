"""Resource baseline of the D1V daemon (d1vd) and, where feasible, the other agents.

Three measurements, all against the scripted local model of `mock_model.py` (no model
money, nothing but the agent is measured):

1. IDLE  - a fresh daemon on a throwaway home, no client connected. Physical footprint
   (`footprint -p`) at the start and the end of the window, CPU time consumed (so the
   average CPU %), and idle wakeups from `top`.
2. LOAD  - 10 sessions and 20 live background tasks (`sleep 600`, started by the model
   through the shell tool with `run_in_background`, two per session). Footprint after
   each stage, and the marginal cost per session and per task.
3. BIG   - one session of --events events (default 50,000), resumed with a new message.
   Per agent: time to open/read it, time from the new message to the first model
   request, and peak memory. d1vd gets the store written directly (python sqlite3, daemon
   stopped) and is read through the RPCs the app uses. Claude Code, Codex and pi get an
   on-disk session of the same conversation (same number of turns) in their own format,
   resumed with their CLI; an agent whose resumed request does not carry the history is
   reported as skipped, never as a number. OpenCode keeps sessions in SQLite with a
   schema this script does not reproduce, so it is skipped.

    python3 bench/agents/resource_bench.py                       # everything, 50,000 events
    python3 bench/agents/resource_bench.py --phases idle --idle-seconds 15 --events 700   # smoke

The user's real daemon is never touched: every process is started here, in its own
process group, and only those PIDs (and the background tasks they started) are killed.

Results: `<out>/resource-results.json` and `<out>/resource-report.md`.
"""

from __future__ import annotations

import argparse
import atexit
import datetime as dt
import json
import os
import platform
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import mock_model  # noqa: E402
import run  # noqa: E402

MODEL = run.MODEL
DEFAULT_D1VD = "/Users/apple/project/d1v_sever/d1v-cli/target/release/d1vd"
EVENTS_PER_TURN = 7  # d1vd: message, turn_started, tool_call, tool_started, tool_result, text, turn_finished
MESSAGES_PER_TURN = 4  # what the model sees: user, assistant tool call, tool result, assistant text
RESUME_PROMPT = "Reply with one short sentence: are you there?"

# --------------------------------------------------------------------------------------
# Processes we started (and only those)

STARTED: list[subprocess.Popen] = []
TRACKED: dict[int, str] = {}  # descendant pid -> command line when seen (background tasks)


def say(message: str) -> None:
    print(message, flush=True)


def ps_table() -> dict[int, tuple[int, int, str]]:
    """pid -> (ppid, rss_kb, command) for every process."""
    try:
        out = subprocess.run(["ps", "-axo", "pid=,ppid=,rss=,command="], capture_output=True,
                             text=True, timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return {}
    table = {}
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) >= 3 and all(p.isdigit() for p in parts[:3]):
            table[int(parts[0])] = (int(parts[1]), int(parts[2]), parts[3] if len(parts) > 3 else "")
    return table


def descendants(root: int, table: dict | None = None) -> list[int]:
    table = table or ps_table()
    children: dict[int, list[int]] = {}
    for pid, (ppid, _rss, _cmd) in table.items():
        children.setdefault(ppid, []).append(pid)
    found, stack = [], [root]
    while stack:
        pid = stack.pop()
        if pid in table:
            found.append(pid)
            stack.extend(children.get(pid, []))
    return found


def track_descendants(root: int) -> None:
    table = ps_table()
    for pid in descendants(root, table):
        if pid != root:
            TRACKED[pid] = table[pid][2]


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except (ProcessLookupError, PermissionError):
        return False


def kill_everything() -> None:
    """Stops what this script started: its process groups, then tracked task processes."""
    for proc in STARTED:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                pass
    deadline = time.time() + 5
    for proc in STARTED:
        while proc.poll() is None and time.time() < deadline:
            time.sleep(0.05)
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
    table = ps_table()
    for pid, command in list(TRACKED.items()):
        # Only a process that is still the one we saw (same command line).
        if pid in table and table[pid][2] == command:
            try:
                os.kill(pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
    TRACKED.clear()


atexit.register(kill_everything)


def popen(cmd, **kwargs) -> subprocess.Popen:
    proc = subprocess.Popen(cmd, start_new_session=True, **kwargs)
    STARTED.append(proc)
    return proc


# --------------------------------------------------------------------------------------
# Measuring one process


def footprint_mb(pid: int) -> float | None:
    """Physical footprint as Activity Monitor's "Memory" column shows it."""
    try:
        out = subprocess.run(["footprint", "-p", str(pid)], capture_output=True, text=True,
                             timeout=20).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    match = re.search(r"Footprint:\s*([\d.,]+)\s*([KMG]?B)", out)
    if not match:
        return None
    value = float(match.group(1).replace(",", ""))
    return value * {"B": 1 / 2**20, "KB": 1 / 1024, "MB": 1, "GB": 1024}[match.group(2)]


def rss_mb(pid: int) -> float | None:
    table = ps_table()
    return table[pid][1] / 1024 if pid in table else None


def tree_rss_mb(pid: int) -> float:
    table = ps_table()
    return sum(table[p][1] for p in descendants(pid, table)) / 1024


def thread_count(pid: int) -> int | None:
    try:
        out = subprocess.run(["ps", "-M", "-p", str(pid)], capture_output=True, text=True,
                             timeout=10).stdout
        return max(0, len(out.strip().splitlines()) - 1)
    except (OSError, subprocess.SubprocessError):
        return None


def cpu_seconds(pid: int) -> float | None:
    """Accumulated CPU time (user + system) from `ps -o cputime`, 10 ms resolution."""
    try:
        out = subprocess.run(["ps", "-o", "cputime=", "-p", str(pid)], capture_output=True,
                             text=True, timeout=10).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None
    if not out:
        return None
    seconds = 0.0
    for part in out.split(":"):
        seconds = seconds * 60 + float(part)
    return seconds


class FootprintPeak(threading.Thread):
    """Polls `footprint` (about 5 times a second) and keeps the highest value."""

    def __init__(self, pid: int) -> None:
        super().__init__(daemon=True)
        self.pid = pid
        self.peak = 0.0
        self.last = 0.0
        self.stop_flag = threading.Event()

    def run(self) -> None:
        while not self.stop_flag.is_set():
            value = footprint_mb(self.pid)
            if value is not None:
                self.last = value
                self.peak = max(self.peak, value)
            self.stop_flag.wait(0.05)

    def stop(self) -> float:
        self.stop_flag.set()
        self.join(timeout=5)
        value = footprint_mb(self.pid)
        if value is not None:
            self.peak = max(self.peak, value)
        return self.peak


# --------------------------------------------------------------------------------------
# The daemon


class Daemon:
    """d1vd on a throwaway home, started and stopped by this script."""

    def __init__(self, binary: str, base: Path, base_url: str) -> None:
        self.binary = binary
        self.home = base  # HOME of the process; the daemon's own data is home/d1v-local
        self.base_url = base_url
        self.proc: subprocess.Popen | None = None
        self.endpoint = ""
        run.D1vd(binary).prepare(base, base_url)
        self.env = run.base_env(base)
        self.env.update(D1V_LOCAL_HOME=str(base / "d1v-local"), D1V_LOCAL_MODEL=MODEL,
                        RUST_LOG="warn")
        self.endpoint = subprocess.run([binary, "--print-endpoint"], env=self.env,
                                       capture_output=True, text=True).stdout.strip()

    @property
    def pid(self) -> int:
        assert self.proc is not None
        return self.proc.pid

    def start(self, timeout: float = 30) -> float:
        """Starts the daemon; returns seconds until its socket accepts connections."""
        started = time.time()
        self.proc = popen([self.binary], env=self.env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        import socket
        while True:
            if self.proc.poll() is not None:
                raise RuntimeError(f"d1vd exited with {self.proc.returncode} at start")
            if os.path.exists(self.endpoint):
                probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                try:
                    probe.connect(self.endpoint)
                    probe.close()
                    return time.time() - started
                except OSError:
                    probe.close()
            if time.time() - started > timeout:
                raise TimeoutError("d1vd socket did not open")
            time.sleep(0.01)

    def connect(self) -> "run.RpcClient":
        return run.RpcClient.connect(self.endpoint, deadline=time.time() + 30)

    def stop(self) -> None:
        if self.proc is None or self.proc.poll() is not None:
            return
        self.proc.send_signal(signal.SIGTERM)
        try:
            self.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            os.killpg(self.proc.pid, signal.SIGKILL)
            self.proc.wait()


# --------------------------------------------------------------------------------------
# 1. Idle


def read_top(proc: subprocess.Popen) -> dict | None:
    try:
        out, _ = proc.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        return None
    rows = [line.split() for line in out.splitlines() if line.strip()]
    rows = [r for r in rows if len(r) == 3 and r[0].isdigit()]
    if not rows:
        return None
    last = rows[-1]
    try:
        return {"idlew": float(last[1].rstrip("+-")), "cpu_pct": float(last[2])}
    except ValueError:
        return None


def phase_idle(args, ctx) -> dict:
    say(f"[idle] starting d1vd, settle {args.settle}s, sampling {args.idle_seconds}s")
    daemon = Daemon(args.d1vd, ctx["work"] / "idle", ctx["base_url"])
    startup = daemon.start()
    pid = daemon.pid
    time.sleep(args.settle)
    window = float(args.idle_seconds)
    # top reports the wakeups of the last interval of its second sample: the whole window.
    top = popen(["top", "-l", "2", "-s", str(int(window)), "-pid", str(pid), "-stats",
                 "pid,idlew,cpu"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    time.sleep(1.5)  # top's first sample is taken at once
    cpu0, t0 = cpu_seconds(pid), time.time()
    start_fp, start_rss = footprint_mb(pid), rss_mb(pid)
    samples = [{"t": 0.0, "footprint_mb": start_fp, "rss_mb": start_rss}]
    while time.time() - t0 < window:
        time.sleep(min(5.0, max(0.1, window - (time.time() - t0))))
        samples.append({"t": round(time.time() - t0, 1), "footprint_mb": footprint_mb(pid),
                        "rss_mb": rss_mb(pid)})
    cpu1, t1 = cpu_seconds(pid), time.time()
    end_fp, end_rss = footprint_mb(pid), rss_mb(pid)
    threads = thread_count(pid)
    top_result = read_top(top)
    daemon.stop()
    footprints = [s["footprint_mb"] for s in samples if s["footprint_mb"] is not None]
    cpu_used = (cpu1 - cpu0) if cpu0 is not None and cpu1 is not None else None
    result = {
        "version": run.D1vd(args.d1vd).version(),
        "startup_s": startup, "settle_s": args.settle, "window_s": t1 - t0,
        "footprint_start_mb": start_fp, "footprint_end_mb": end_fp,
        "footprint_min_mb": min(footprints) if footprints else None,
        "footprint_max_mb": max(footprints) if footprints else None,
        "rss_start_mb": start_rss, "rss_end_mb": end_rss, "threads": threads,
        "cpu_seconds": cpu_used,
        "cpu_pct_avg": cpu_used / (t1 - t0) * 100 if cpu_used is not None else None,
        "top": top_result, "samples": samples,
    }
    say(f"[idle] footprint {fmt1(start_fp)} -> {fmt1(end_fp)} MB, cpu "
        f"{fmt2(result['cpu_pct_avg'])}% ({fmt2(cpu_used)} s), top {top_result}")
    return result


# --------------------------------------------------------------------------------------
# 2. Load


def plan_last_message(api, body, info):
    """Like the mock's own plan, but a tool call whenever the *last* message is not a tool
    result, so a session that already ran a tool call is asked for another one."""
    if mock_model.RECORD.snapshot()["scenario"] != "tool":
        return "text", None
    messages = body.get("messages") or []
    if messages and messages[-1].get("role") == "tool":
        return "text", None
    tool = mock_model.shell_tool(body.get("tools") or [])
    if tool is None:
        return "text", None
    return "tool", {"name": tool[0], "args": tool[1]}


def drain_turns(client, session_ids: set, timeout: float) -> None:
    """Reads notifications until every session in the set has finished a turn."""
    pending = set(session_ids)
    queue, client.notes = client.notes, []
    deadline = time.time() + timeout
    client.sock.settimeout(5)
    while pending:
        if time.time() > deadline:
            raise TimeoutError(f"turns did not finish: {sorted(pending)}")
        if queue:
            note = queue.pop(0)
        else:
            try:
                note = client.read_frame()
            except OSError:
                continue
        if note.get("method") != "event":
            continue
        event = note.get("params") or {}
        if event.get("type") == "turn_finished":
            outcome = event.get("outcome")
            if outcome not in (None, "completed"):
                raise RuntimeError(f"turn finished with outcome {outcome}")
            pending.discard(event.get("session_id"))
    client.sock.settimeout(run.TIMEOUT)


def count_tasks(client) -> dict:
    tasks = client.call("tasks.list", {"include_finished": False})["tasks"]
    counts: dict = {}
    for task in tasks:
        key = f"{task.get('kind')}:{task.get('state')}"
        counts[key] = counts.get(key, 0) + 1
    return {"total": len(tasks), "by_kind_state": counts,
            "running": sum(1 for t in tasks if t.get("state") == "running")}


def phase_load(args, ctx) -> dict:
    sessions_n, per = args.sessions, args.tasks_per_session
    say(f"[load] {sessions_n} sessions x {per} background tasks")
    daemon = Daemon(args.d1vd, ctx["work"] / "load", ctx["base_url"])
    daemon.start()
    pid = daemon.pid
    time.sleep(args.settle)
    stages: list[dict] = []

    def stage(name: str, extra: dict | None = None) -> None:
        time.sleep(2)  # let allocations settle
        track_descendants(pid)
        entry = {"stage": name, "footprint_mb": footprint_mb(pid), "rss_mb": rss_mb(pid),
                 "tree_rss_mb": tree_rss_mb(pid), "threads": thread_count(pid),
                 "processes": len(descendants(pid)), **(extra or {})}
        stages.append(entry)
        say(f"[load] {name}: footprint {fmt1(entry['footprint_mb'])} MB, tree RSS "
            f"{fmt1(entry['tree_rss_mb'])} MB, {entry['processes']} processes")

    original_plan = mock_model.plan_reply
    mock_model.plan_reply = plan_last_message
    client = None
    ids: list[str] = []
    try:
        stage("daemon idle")
        client = daemon.connect()
        stage("client connected")
        mock_model.RECORD.reset("tool", command="sleep 600",
                                extra_args={"run_in_background": True})
        for _ in range(sessions_n):
            session = client.call("sessions.create", {
                "cwd": str(ctx["project"]), "provider": "bench", "model": MODEL,
                "preset": "full_access"})
            ids.append(session["id"])
            client.call("events.subscribe", {"session_id": session["id"]})
        stage(f"{sessions_n} sessions created and subscribed")
        for round_no in range(1, per + 1):
            for session_id in ids:
                client.call("sessions.send", {"session_id": session_id,
                                              "text": f"Start background job {round_no}."})
            drain_turns(client, set(ids), timeout=120)
            time.sleep(0.5)
            stage(f"{sessions_n * round_no} background tasks started", {"tasks": count_tasks(client)})
        tasks = count_tasks(client)
        verified = tasks["running"] == sessions_n * per
        say(f"[load] tasks: {tasks} -> {'verified' if verified else 'NOT as expected'}")
    finally:
        cleanup = {"stopped_via_rpc": False, "left_running": None}
        try:
            if client is not None:
                track_descendants(pid)
                for session_id in ids:
                    client.call("tasks.stop_session", {"session_id": session_id})
                deadline = time.time() + 20
                while time.time() < deadline and count_tasks(client)["running"]:
                    time.sleep(0.2)
                cleanup["stopped_via_rpc"] = True
                cleanup["left_running"] = count_tasks(client)["running"]
                client.close()
        except Exception as error:  # noqa: BLE001
            cleanup["error"] = f"{type(error).__name__}: {error}"
        mock_model.plan_reply = original_plan
        daemon.stop()
        kill_everything_tasks()
    base = stages[0]["footprint_mb"]
    after_sessions = stages[2]["footprint_mb"] if len(stages) > 2 else None
    final = stages[-1]
    first_tasks = stages[3] if len(stages) > 3 else None
    result = {
        "sessions": sessions_n, "tasks_requested": sessions_n * per, "tasks": tasks,
        "tasks_verified": verified, "stages": stages, "cleanup": cleanup,
        "per_session_kb": ((after_sessions - stages[1]["footprint_mb"]) / sessions_n * 1024
                           if after_sessions is not None else None),
        "per_task_kb": ((final["footprint_mb"] - after_sessions) / max(1, tasks["running"]) * 1024
                        if after_sessions is not None else None),
        "per_task_tree_kb": ((final["tree_rss_mb"] - stages[2]["tree_rss_mb"])
                             / max(1, tasks["running"]) * 1024 if len(stages) > 2 else None),
        "total_vs_idle_mb": final["footprint_mb"] - base if base is not None else None,
        "first_stage_tasks": first_tasks and first_tasks.get("tasks"),
    }
    return result


def kill_everything_tasks() -> None:
    """Background tasks that outlived the daemon (only ones this script saw)."""
    table = ps_table()
    for pid, command in list(TRACKED.items()):
        if pid in table and table[pid][2] == command:
            try:
                os.kill(pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
    TRACKED.clear()


# --------------------------------------------------------------------------------------
# 3. Big session

USER_TEXT = ("Please look at the failing test number {i} in the parser module and work out "
             "why it fails after the latest refactor, then fix it.")
CALL_COMMAND = "cargo test -p parser --lib parse_case_{i} -- --nocapture"
RESULT_TEXT = ("running 1 test\ntest parse_case_{i} ... FAILED\n\nfailures:\n\n---- "
               "parse_case_{i} stdout ----\nthread 'parse_case_{i}' panicked at "
               "src/parser.rs:{line}:9:\nassertion `left == right` failed\n  left: Token(Ident)\n"
               " right: Token(Number)\n\ntest result: FAILED. 0 passed; 1 failed\n[exit code: 101]")
ANSWER_TEXT = ("The parser treats the identifier as a number after the refactor because the "
               "lookahead table was not updated. I changed the table entry in src/parser.rs "
               "and the test passes now.")


def turns_for(events: int) -> int:
    return max(1, events // EVENTS_PER_TURN)


def build_d1vd_rows(turns: int, now_ms: int) -> list[tuple]:
    """(seq, at, kind, turn_id, call_id, body_json) rows for the events table."""
    rows = []
    seq = 0
    step = 1000

    def add(kind, turn_id, call_id, body):
        nonlocal seq
        seq += 1
        body = dict(body, type=kind)
        rows.append((seq, now_ms - (turns * EVENTS_PER_TURN - seq) * step // 7, kind, turn_id,
                     call_id, json.dumps(body, separators=(",", ":"))))

    for i in range(turns):
        turn_id, call_id = f"turn_{i:07d}", f"call_{i:07d}"
        add("message", None, None, {"source": {"kind": "user"}, "text": USER_TEXT.format(i=i)})
        add("turn_started", turn_id, None, {"turn_id": turn_id})
        add("tool_call", turn_id, call_id, {"turn_id": turn_id, "call_id": call_id,
                                            "name": "shell",
                                            "arguments": {"command": CALL_COMMAND.format(i=i)}})
        add("tool_started", turn_id, call_id, {"turn_id": turn_id, "call_id": call_id})
        add("tool_result", turn_id, call_id, {"turn_id": turn_id, "call_id": call_id,
                                              "status": "ok",
                                              "output": RESULT_TEXT.format(i=i, line=40 + i % 90)})
        add("assistant_text", turn_id, None, {"turn_id": turn_id, "text": ANSWER_TEXT})
        add("turn_finished", turn_id, None, {"turn_id": turn_id, "outcome": "completed",
                                             "usage": {"input_tokens": 1200, "output_tokens": 90,
                                                       "cached_tokens": 0}})
    return rows


def write_d1vd_store(db_path: Path, session_id: str, turns: int) -> int:
    """Appends the synthetic conversation to a session the daemon created, with the daemon
    stopped. Same rows the daemon writes (see d1v-store/src/lib.rs, EncodedEvent)."""
    now_ms = int(time.time() * 1000)
    rows = build_d1vd_rows(turns, now_ms)
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA journal_mode = WAL")
        with conn:
            start = conn.execute("SELECT last_seq FROM sessions WHERE id=?",
                                 (session_id,)).fetchone()[0]
            conn.executemany(
                "INSERT INTO events(session_id, seq, at, agent_path, kind, turn_id, call_id, body)"
                " VALUES (?, ?, ?, '[\"main\"]', ?, ?, ?, ?)",
                [(session_id, start + seq, at, kind, turn, call, body)
                 for seq, at, kind, turn, call, body in rows])
            conn.execute("UPDATE sessions SET last_seq=?, updated_at=? WHERE id=?",
                         (start + len(rows), now_ms, session_id))
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    finally:
        conn.close()
    return len(rows)


def find_db(home: Path) -> Path:
    candidates = [p for p in (home / "d1v-local").rglob("*") if p.suffix in (".db", ".sqlite",
                                                                              ".sqlite3")]
    if not candidates:
        raise FileNotFoundError(f"no database under {home / 'd1v-local'}")
    return max(candidates, key=lambda p: p.stat().st_size)


def first_requests(t_send: float, wait: float) -> dict:
    """Polls the mock's record until a model request after t_send shows up."""
    deadline = time.time() + wait
    while time.time() < deadline:
        record = mock_model.RECORD.snapshot()["requests"]
        model = [r for r in record if r["api"] in ("chat", "responses", "anthropic")
                 and r["t"] >= t_send - 0.001]
        loop = [r for r in model if r.get("tools")]
        if loop:
            return {"any": min(model, key=lambda r: r["t"]), "loop": loop[0]}
        time.sleep(0.002)
    return {}


def big_d1vd(args, ctx) -> dict:
    turns = turns_for(args.events)
    expected_events = turns * EVENTS_PER_TURN
    say(f"[big:d1vd] {turns} turns = {expected_events} events")
    base = ctx["work"] / "big-d1vd"
    daemon = Daemon(args.d1vd, base, ctx["base_url"])
    daemon.start()
    client = daemon.connect()
    session = client.call("sessions.create", {"cwd": str(ctx["project"]), "provider": "bench",
                                              "model": MODEL, "preset": "full_access"})
    session_id = session["id"]
    client.close()
    daemon.stop()
    t0 = time.time()
    written = write_d1vd_store(find_db(base), session_id, turns)
    build_s = time.time() - t0
    db_mb = find_db(base).stat().st_size / 2**20
    say(f"[big:d1vd] wrote {written} events in {build_s:.1f}s, database {db_mb:.0f} MB")

    mock_model.RECORD.reset("text")
    started = time.time()
    daemon.start()
    pid = daemon.pid
    sampler = run.TreeSampler(pid)
    sampler.start()
    peak_fp = FootprintPeak(pid)
    peak_fp.start()
    result: dict = {"events": written, "turns": turns, "build_s": build_s, "db_mb": db_mb,
                    "startup_s": time.time() - started}
    try:
        time.sleep(1.0)
        result["footprint_before_mb"] = footprint_mb(pid)

        def timed(name, fn):
            t = time.time()
            value = fn()
            result[name] = (time.time() - t) * 1000
            return value

        client = daemon.connect()
        timed("sessions_list_ms", lambda: client.call("sessions.list", {}))
        got = timed("sessions_get_ms", lambda: client.call("sessions.get",
                                                            {"session_id": session_id}))
        result["last_seq"] = got["session"]["last_seq"]
        page = timed("events_list_page_ms", lambda: client.call(
            "events.list", {"session_id": session_id, "before_seq": result["last_seq"] + 1,
                            "limit": 200}))
        result["events_list_page_events"] = len(page["events"])
        client.close()

        tail = daemon.connect()
        timed("subscribe_tail_ms", lambda: tail.call(
            "events.subscribe", {"session_id": session_id, "tail": 200}))
        result["subscribe_tail_events"] = sum(1 for n in tail.notes if n.get("method") == "event")
        tail.notes = []

        # Whole log in one subscribe (what the app does without `tail`). The daemon closes a
        # connection that has more than hub::QUEUE_CAPACITY (4096) frames waiting, so a long
        # session cannot be replayed this way: record that instead of failing.
        full = daemon.connect()
        t_full = time.time()
        try:
            sub = full.call("events.subscribe", {"session_id": session_id})
            result["subscribe_full_ms"] = (time.time() - t_full) * 1000
            result["subscribe_full_events"] = sum(1 for n in full.notes
                                                  if n.get("method") == "event")
            result["subscribe_full_from_seq"] = sub.get("from_seq")
        except (ConnectionError, OSError) as error:
            result["subscribe_full_error"] = (
                f"{type(error).__name__}: {error} after {(time.time() - t_full) * 1000:.0f} ms "
                "(daemon queue limit is 4096 frames)")
        full.close()
        # The whole log read in pages (events.list, 500 per page).
        pager = daemon.connect()
        t_pages, after, pages, total = time.time(), 0, 0, 0
        while True:
            reply = pager.call("events.list", {"session_id": session_id, "after_seq": after,
                                               "limit": 500})
            pages += 1
            total += len(reply["events"])
            if not reply["has_more"] or not reply["events"]:
                break
            after = reply["events"][-1]["seq"]
        result["paged_read_ms"] = (time.time() - t_pages) * 1000
        result["paged_read_pages"], result["paged_read_events"] = pages, total
        pager.close()
        result["footprint_after_open_mb"] = footprint_mb(pid)

        # Resume: a new message on the session, the way the app sends one.
        mock_model.RECORD.reset("text")
        t_send = time.time()
        tail.call("sessions.send", {"session_id": session_id, "text": RESUME_PROMPT})
        result["send_ack_ms"] = (time.time() - t_send) * 1000
        found = first_requests(t_send, args.resume_timeout)
        if not found:
            result["error"] = "no model request arrived after sessions.send"
        else:
            result["first_request_ms"] = (found["any"]["t"] - t_send) * 1000
            result["first_loop_request_ms"] = (found["loop"]["t"] - t_send) * 1000
            result["request_messages"] = found["loop"].get("messages")
            result["request_bytes"] = found["loop"]["bytes"]
            result["history_ratio"] = (found["loop"].get("messages") or 0) / (turns * MESSAGES_PER_TURN)
            result["history_ok"] = result["history_ratio"] >= 0.9
        try:
            drain_turns(tail, {session_id}, timeout=args.resume_timeout)
        except Exception as error:  # noqa: BLE001
            result["turn_error"] = f"{type(error).__name__}: {error}"
        result["footprint_after_resume_mb"] = footprint_mb(pid)
        tail.close()
    finally:
        result["peak_footprint_mb"] = peak_fp.stop()
        result["peak_rss_mb"], result["procs"] = sampler.stop()
        daemon.stop()
    say(f"[big:d1vd] open: get {fmt0(result.get('sessions_get_ms'))} ms, tail "
        f"{fmt0(result.get('subscribe_tail_ms'))} ms, full subscribe "
        f"{fmt0(result.get('subscribe_full_ms')) if 'subscribe_full_ms' in result else 'refused'} ms, "
        f"paged {fmt0(result.get('paged_read_ms'))} ms; first request "
        f"{fmt0(result.get('first_loop_request_ms'))} ms; peak {fmt1(result['peak_footprint_mb'])} MB")
    return result


# ---- Other agents: sessions in their own formats ------------------------------------


def iso(ms: int) -> str:
    return dt.datetime.fromtimestamp(ms / 1000, dt.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%S.") + f"{ms % 1000:03d}Z"


def new_pi_session(home: Path, project: Path, turns: int) -> tuple[Path, str, int]:
    cwd = str(project.resolve())
    session_id = str(uuid.uuid4())
    root = home / ".pi" / "agent" / "sessions" / ("--" + cwd.strip("/").replace("/", "-") + "--")
    root.mkdir(parents=True, exist_ok=True)
    now = int(time.time() * 1000) - turns * 4000
    path = root / f"{iso(now).replace(':', '-').replace('.', '-')}_{session_id}.jsonl"
    usage = {"input": 1200, "output": 90, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 1290,
             "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}
    lines = [json.dumps({"type": "session", "version": 3, "id": session_id,
                         "timestamp": iso(now), "cwd": cwd})]
    parent = None
    count = 0

    def entry(message: dict) -> None:
        nonlocal parent, now, count
        now += 1000
        entry_id = uuid.uuid4().hex[:8]
        message["timestamp"] = now
        lines.append(json.dumps({"type": "message", "id": entry_id, "parentId": parent,
                                 "timestamp": iso(now), "message": message}))
        parent = entry_id
        count += 1

    for i in range(turns):
        call_id = f"call_{i:07d}"
        entry({"role": "user", "content": [{"type": "text", "text": USER_TEXT.format(i=i)}]})
        entry({"role": "assistant", "content": [{"type": "toolCall", "id": call_id, "name": "bash",
                                                 "arguments": {"command": CALL_COMMAND.format(i=i)}}],
               "api": "openai-completions", "provider": "bench", "model": MODEL, "usage": usage,
               "stopReason": "toolUse"})
        entry({"role": "toolResult", "toolCallId": call_id, "toolName": "bash",
               "content": [{"type": "text", "text": RESULT_TEXT.format(i=i, line=40 + i % 90)}],
               "isError": False})
        entry({"role": "assistant", "content": [{"type": "text", "text": ANSWER_TEXT}],
               "api": "openai-completions", "provider": "bench", "model": MODEL, "usage": usage,
               "stopReason": "stop"})
    path.write_text("\n".join(lines) + "\n")
    return path, session_id, count


def new_claude_session(home: Path, project: Path, turns: int, version: str) -> tuple[Path, str, int]:
    cwd = str(project.resolve())
    session_id = str(uuid.uuid4())
    root = home / ".claude" / "projects" / re.sub(r"[^A-Za-z0-9]", "-", cwd)
    root.mkdir(parents=True, exist_ok=True)
    path = root / f"{session_id}.jsonl"
    now = int(time.time() * 1000) - turns * 4000
    usage = {"input_tokens": 1200, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0,
             "output_tokens": 90}
    common = {"isSidechain": False, "userType": "external", "entrypoint": "sdk-cli", "cwd": cwd,
              "sessionId": session_id, "version": version, "gitBranch": "main"}
    lines = []
    parent = None
    count = 0

    def add(record: dict) -> None:
        nonlocal parent, now, count
        now += 1000
        record_id = str(uuid.uuid4())
        lines.append(json.dumps(dict(record, parentUuid=parent, uuid=record_id,
                                     timestamp=iso(now), **common)))
        parent = record_id
        count += 1

    for i in range(turns):
        tool_id = f"toolu_{i:07d}"
        add({"type": "user", "message": {"role": "user", "content": USER_TEXT.format(i=i)}})
        add({"type": "assistant", "message": {
            "id": f"msg_{i:07d}a", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5",
            "content": [{"type": "tool_use", "id": tool_id, "name": "Bash",
                         "input": {"command": CALL_COMMAND.format(i=i)}}],
            "stop_reason": "tool_use", "stop_sequence": None, "usage": usage}})
        add({"type": "user", "message": {"role": "user", "content": [
            {"tool_use_id": tool_id, "type": "tool_result",
             "content": RESULT_TEXT.format(i=i, line=40 + i % 90), "is_error": False}]}})
        add({"type": "assistant", "message": {
            "id": f"msg_{i:07d}b", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5",
            "content": [{"type": "text", "text": ANSWER_TEXT}], "stop_reason": "end_turn",
            "stop_sequence": None, "usage": usage}})
    path.write_text("\n".join(lines) + "\n")
    return path, session_id, count


def new_codex_session(home: Path, project: Path, turns: int, version: str) -> tuple[Path, str, int]:
    cwd = str(project.resolve())
    session_id = str(uuid.uuid4())
    now = int(time.time() * 1000) - turns * 4000
    stamp = dt.datetime.fromtimestamp(now / 1000, dt.timezone.utc)
    root = home / ".codex" / "sessions" / f"{stamp:%Y/%m/%d}"
    root.mkdir(parents=True, exist_ok=True)
    path = root / f"rollout-{stamp:%Y-%m-%dT%H-%M-%S}-{session_id}.jsonl"
    lines = []
    ordinal = 0
    count = 0

    def add(kind: str, payload: dict) -> None:
        nonlocal ordinal, now
        now += 5
        lines.append(json.dumps({"timestamp": iso(now), "ordinal": ordinal, "type": kind,
                                 "payload": payload}))
        ordinal += 1

    add("session_meta", {"session_id": session_id, "id": session_id, "timestamp": iso(now),
                         "cwd": cwd, "runtime_workspace_roots": [cwd], "originator": "codex_exec",
                         "cli_version": version, "source": "exec", "thread_source": "user",
                         "model_provider": "bench"})
    for i in range(turns):
        call_id = f"call_{i:07d}"
        add("response_item", {"type": "message", "id": f"msg_u{i:07d}", "role": "user",
                              "content": [{"type": "input_text", "text": USER_TEXT.format(i=i)}]})
        add("response_item", {"type": "function_call", "status": "completed", "id": f"fc_{i:07d}",
                              "name": "exec_command", "call_id": call_id,
                              "arguments": json.dumps({"cmd": CALL_COMMAND.format(i=i)})})
        add("response_item", {"type": "function_call_output", "id": f"fco_{i:07d}",
                              "call_id": call_id,
                              "output": RESULT_TEXT.format(i=i, line=40 + i % 90)})
        add("response_item", {"type": "message", "status": "completed", "id": f"msg_a{i:07d}",
                              "role": "assistant",
                              "content": [{"type": "output_text", "text": ANSWER_TEXT,
                                           "annotations": []}]})
        count += 4
    path.write_text("\n".join(lines) + "\n")
    return path, session_id, count


def big_cli_agent(name: str, args, ctx) -> dict:
    """Resume a synthetic session of `turns` turns with the agent's own CLI."""
    agents = {"claude": run.ClaudeCode(), "codex": run.Codex(), "pi": run.Pi()}
    agent = agents[name]
    if not agent.available():
        return {"skipped": f"{name} is not installed"}
    turns = turns_for(args.events)
    home = ctx["work"] / f"big-{name}"
    home.mkdir(parents=True, exist_ok=True)
    agent.prepare(home, ctx["base_url"])
    project = ctx["project"]
    version = agent.version()
    t0 = time.time()
    if name == "pi":
        path, session_id, records = new_pi_session(home, project, turns)
    elif name == "claude":
        path, session_id, records = new_claude_session(home, project, turns,
                                                       version.split()[0])
    else:
        path, session_id, records = new_codex_session(home, project, turns,
                                                      version.split()[-1])
    build_s = time.time() - t0
    size_mb = path.stat().st_size / 2**20
    say(f"[big:{name}] wrote {records} messages ({turns} turns), {size_mb:.0f} MB in {build_s:.1f}s")

    cmd, env = agent.command(home, ctx["base_url"], RESUME_PROMPT)
    if name == "pi":
        cmd = [c for c in cmd if c != "--no-session"]
        cmd[1:1] = ["--session", str(path)]
    elif name == "claude":
        cmd += ["--resume", session_id]
    else:
        # codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]
        cmd = [agent.binary, "exec", "resume", "--skip-git-repo-check",
               "--dangerously-bypass-approvals-and-sandbox", "-m", agent.model, session_id,
               RESUME_PROMPT]
    mock_model.RECORD.reset("text")
    started = time.time()
    proc = popen(cmd, cwd=project, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                 stderr=subprocess.PIPE, text=True)
    sampler = run.TreeSampler(proc.pid)
    sampler.start()
    result: dict = {"turns": turns, "records": records, "build_s": build_s, "file_mb": size_mb,
                    "version": version}
    found = first_requests(started, args.resume_timeout)
    if found:
        result["first_request_ms"] = (found["any"]["t"] - started) * 1000
        result["first_loop_request_ms"] = (found["loop"]["t"] - started) * 1000
        result["request_messages"] = found["loop"].get("messages")
        result["request_bytes"] = found["loop"]["bytes"]
        result["history_ratio"] = (found["loop"].get("messages") or 0) / (turns * MESSAGES_PER_TURN)
        result["history_ok"] = result["history_ratio"] >= 0.9
    try:
        stdout, stderr = proc.communicate(timeout=args.resume_timeout)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        stdout, stderr = proc.communicate()
    result["total_ms"] = (time.time() - started) * 1000
    result["exit"] = proc.returncode
    result["peak_rss_mb"], result["procs"] = sampler.stop()
    result["output"] = (stdout or "")[-200:]
    result["stderr"] = (stderr or "")[-400:]
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except (ProcessLookupError, PermissionError):
        pass
    if not found:
        result["skipped"] = "no model request arrived after resuming (format not accepted?)"
    elif not result.get("history_ok"):
        result["skipped"] = (f"resumed request carried {result.get('request_messages')} messages, "
                             f"expected about {turns * MESSAGES_PER_TURN}: the agent did not load "
                             "the synthetic history (or compacted it first), so no honest number")
    say(f"[big:{name}] " + (result.get("skipped") or
                            f"first request {fmt0(result['first_loop_request_ms'])} ms, total "
                            f"{fmt0(result['total_ms'])} ms, peak {fmt1(result['peak_rss_mb'])} MB"))
    shutil.rmtree(home, ignore_errors=True)
    return result


# --------------------------------------------------------------------------------------
# Report


def fmt0(value):
    return "-" if value is None else f"{value:,.0f}"


def fmt1(value):
    return "-" if value is None else f"{value:,.1f}"


def fmt2(value):
    return "-" if value is None else f"{value:,.2f}"


def report(results: dict, versions: dict, args) -> str:
    lines = ["# Resource baseline (scripted local model)", "",
             f"- Date: {dt.datetime.now().isoformat(timespec='seconds')}",
             f"- Machine: {run.machine()}",
             "- Versions: " + ", ".join(f"{k} {v}" for k, v in versions.items()),
             f"- Big session: {args.events:,} events requested "
             f"({turns_for(args.events):,} turns; d1vd stores {EVENTS_PER_TURN} events per turn, "
             f"the others {MESSAGES_PER_TURN} messages per turn: same conversation)",
             "- Memory: d1vd columns are physical footprint (`footprint -p`, what Activity "
             "Monitor shows) unless marked RSS; other agents are process-tree RSS, sampled every "
             "10 ms (their footprint is not sampled).", ""]
    idle = results.get("idle")
    if idle:
        top = idle.get("top") or {}
        lines += [f"## Idle d1vd ({idle['window_s']:.0f} s window, no client connected)", "",
                  "| Footprint start MB | Footprint end MB | Min / max MB | RSS end MB | Threads | "
                  "CPU time s | Avg CPU % | top IDLEW (window) |", "|---|---|---|---|---|---|---|---|",
                  f"| {fmt1(idle['footprint_start_mb'])} | {fmt1(idle['footprint_end_mb'])} | "
                  f"{fmt1(idle['footprint_min_mb'])} / {fmt1(idle['footprint_max_mb'])} | "
                  f"{fmt1(idle['rss_end_mb'])} | {idle['threads']} | {fmt2(idle['cpu_seconds'])} | "
                  f"{fmt2(idle['cpu_pct_avg'])} | {fmt1(top.get('idlew'))} |", "",
                  f"Daemon start to socket ready: {idle['startup_s'] * 1000:,.0f} ms; settled "
                  f"{idle['settle_s']} s before the window. CPU time has 10 ms resolution. IDLEW is "
                  "the wakeup figure `top` prints for its second sample (the whole window).", ""]
    load = results.get("load")
    if load:
        lines += [f"## Load: {load['sessions']} sessions, {load['tasks_requested']} background "
                  "tasks (d1vd)", "",
                  "| Stage | Footprint MB | Tree RSS MB | Processes | Running tasks |",
                  "|---|---|---|---|---|"]
        for stage in load["stages"]:
            running = (stage.get("tasks") or {}).get("running")
            lines.append(f"| {stage['stage']} | {fmt1(stage['footprint_mb'])} | "
                         f"{fmt1(stage['tree_rss_mb'])} | {stage['processes']} | "
                         f"{'-' if running is None else running} |")
        lines += ["", f"- 20 live tasks verified through `tasks.list`: "
                      f"**{'yes' if load['tasks_verified'] else 'NO'}** ({load['tasks']})",
                  f"- Marginal daemon footprint per session: {fmt0(load['per_session_kb'])} KB; "
                  f"per background task: {fmt0(load['per_task_kb'])} KB (tree RSS incl. the task's own "
                  f"processes: {fmt0(load['per_task_tree_kb'])} KB)",
                  f"- Whole load vs idle daemon: +{fmt1(load['total_vs_idle_mb'])} MB",
                  f"- Cleanup: {load['cleanup']}", ""]
    big = results.get("big") or {}
    if big:
        lines += ["## Big session (resume with a new message)", "",
                  "| Agent | Size | Open/read ms | First request ms | Request msgs (bytes) | "
                  "Total ms | Peak memory MB | Notes |", "|---|---|---|---|---|---|---|---|"]
        for name, row in big.items():
            if row.get("skipped") and not row.get("first_loop_request_ms"):
                lines.append(f"| {name} | - | - | - | - | - | - | skipped: {row['skipped']} |")
                continue
            if name == "d1vd":
                full = (fmt0(row.get("subscribe_full_ms")) if row.get("subscribe_full_ms")
                        is not None else "refused (queue limit)")
                opened = (f"get {fmt0(row.get('sessions_get_ms'))}; tail-200 subscribe "
                          f"{fmt0(row.get('subscribe_tail_ms'))}; full-log subscribe {full}; "
                          f"whole log by events.list {fmt0(row.get('paged_read_ms'))} "
                          f"({row.get('paged_read_pages')} pages)")
                size = f"{row['events']:,} events, DB {row['db_mb']:.0f} MB"
                total = "-"
                peak = f"{fmt1(row['peak_footprint_mb'])} footprint ({fmt1(row['peak_rss_mb'])} RSS)"
            else:
                opened = "n/a (read inside the first request)"
                size = f"{row['records']:,} messages, file {row['file_mb']:.0f} MB"
                total = fmt0(row.get("total_ms"))
                peak = f"{fmt1(row['peak_rss_mb'])} RSS ({row['procs']} procs)"
            ratio = row.get("history_ratio")
            note = ""
            if row.get("history_ok"):
                note = ("full history in the request" if ratio >= 0.999 else
                        f"{ratio * 100:.0f}% of the history messages in the request "
                        "(the rest was dropped or merged by the agent)")
            if row.get("skipped"):
                note = f"WARNING: {row['skipped']}"
            lines.append(f"| {name} | {size} | {opened} | {fmt0(row.get('first_loop_request_ms'))} | "
                         f"{row.get('request_messages')} ({fmt0(row.get('request_bytes'))}) | "
                         f"{total} | {peak} | {note} |")
        lines.append("")
        lines += ["First request ms: from `sessions.send` (d1vd) or process launch (the others) to "
                  "the first model request that offers tools, as seen by the mock. The others "
                  "include process start-up, which d1vd (already running) does not pay; the d1vd "
                  "daemon's own start-up with a 50k-event store is in the JSON (`startup_s`).", ""]
    skipped = results.get("skipped") or {}
    for name, why in skipped.items():
        lines.append(f"- Skipped {name}: {why}")
    if skipped:
        lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="Resource baseline of d1vd and other agents.")
    parser.add_argument("--d1vd", default=os.environ.get("D1VD_BIN", DEFAULT_D1VD))
    parser.add_argument("--phases", default="idle,load,big")
    parser.add_argument("--agents", default="d1vd,pi,claude,codex,opencode",
                        help="agents for the big-session phase")
    parser.add_argument("--idle-seconds", type=int, default=120)
    parser.add_argument("--settle", type=float, default=5.0,
                        help="seconds the daemon settles before it is measured")
    parser.add_argument("--sessions", type=int, default=10)
    parser.add_argument("--tasks-per-session", type=int, default=2)
    parser.add_argument("--events", type=int, default=50_000)
    parser.add_argument("--resume-timeout", type=float, default=300)
    parser.add_argument("--out", default=None, help="results folder (default: a temp folder)")
    parser.add_argument("--keep-work", action="store_true", help="keep the scratch folder")
    args = parser.parse_args()

    phases = [p.strip() for p in args.phases.split(",") if p.strip()]
    out = Path(args.out or tempfile.mkdtemp(prefix="agent-resource-"))
    out.mkdir(parents=True, exist_ok=True)
    d1vd = run.D1vd(args.d1vd)
    if not d1vd.available():
        sys.exit(f"d1vd not found or not executable: {args.d1vd}")

    work = Path(tempfile.mkdtemp(prefix="d1vres-"))
    probe = subprocess.run([args.d1vd, "--print-endpoint"], capture_output=True, text=True,
                           env=dict(run.base_env(work), D1V_LOCAL_HOME=str(work / "big-d1vd" /
                                                                          "d1v-local"))).stdout.strip()
    if len(probe) > 95:  # unix socket paths are limited to about 104 bytes
        shutil.rmtree(work, ignore_errors=True)
        work = Path(tempfile.mkdtemp(prefix="d1vres-", dir="/tmp"))

    def stop_signal(_signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop_signal)
    server = mock_model.serve(0)
    base_url = f"http://127.0.0.1:{server.server_address[1]}"
    project = run.make_project(work)
    ctx = {"work": work, "base_url": base_url, "project": project}
    versions = {"d1vd": d1vd.version()}
    results: dict = {"machine": run.machine(), "args": vars(args), "skipped": {}}
    try:
        if "idle" in phases:
            results["idle"] = phase_idle(args, ctx)
        if "load" in phases:
            results["load"] = phase_load(args, ctx)
        if "big" in phases:
            results["big"] = {}
            for name in [a.strip() for a in args.agents.split(",") if a.strip()]:
                try:
                    if name == "d1vd":
                        results["big"][name] = big_d1vd(args, ctx)
                    elif name in ("claude", "codex", "pi"):
                        row = big_cli_agent(name, args, ctx)
                        if row.get("version"):
                            versions[name] = row["version"]
                        if row.get("skipped") and not row.get("first_loop_request_ms"):
                            results["skipped"][name] = row["skipped"]
                        results["big"][name] = row
                    elif name == "opencode":
                        results["skipped"][name] = (
                            "sessions live in SQLite (opencode.db) with a schema this script does "
                            "not reproduce; synthesising it would be a guess")
                    else:
                        results["skipped"][name] = "unknown agent"
                except Exception as error:  # noqa: BLE001
                    results["skipped"][name] = f"failed: {type(error).__name__}: {error}"
                    say(f"[big:{name}] failed: {error}")
    finally:
        server.shutdown()
        kill_everything()
        if not args.keep_work:
            shutil.rmtree(work, ignore_errors=True)
    results["versions"] = versions
    (out / "resource-results.json").write_text(json.dumps(results, indent=2, default=str))
    text = report(results, versions, args)
    (out / "resource-report.md").write_text(text)
    print()
    print(text)
    print(f"results: {out}/resource-results.json, {out}/resource-report.md")


if __name__ == "__main__":
    main()
