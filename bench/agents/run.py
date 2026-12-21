"""Compare coding agents on one machine against a scripted local model.

Each agent gets the same prompt, a clean home of its own (no user settings, skills or
MCP servers), and a local model server (`mock_model.py`) instead of a real model, so a
run costs nothing and measures only the agent itself:

- total time from launch to the finished answer
- time from launch to the first model request
- model requests per task, and the first main request's size: system prompt
  characters, tool count and tool-definition bytes (the fixed cost every request pays)
- peak memory of the agent's whole process tree

Scenarios: `text` (answer one question) and `tool` (run `echo bench-ok` with the shell
tool, then answer). d1vd is a daemon: its cold run includes starting the daemon; a
warm turn on the already running daemon is measured as `d1vd (warm)`, which is what the
D1V app pays for every message after the first.

    python3 bench/agents/run.py                      # all agents found, both scenarios
    python3 bench/agents/run.py --agents d1vd,claude --runs 10 --scenarios tool
    python3 bench/agents/run.py --out /tmp/agent-bench

Results: `<out>/results.json` (every run) and `<out>/report.md` (medians).
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import platform
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import mock_model  # noqa: E402

MODEL = "fake-model"
PROMPTS = {
    "text": "Reply with one short sentence: what is 2 + 2?",
    "tool": "Run the shell command `echo bench-ok` and tell me what it printed.",
}
DEFAULT_D1VD = "/Applications/D1V.app/Contents/Helpers/d1vd"
TIMEOUT = 180


# --------------------------------------------------------------------------------------
# Process-tree memory


class TreeSampler(threading.Thread):
    """Polls `ps` and keeps the peak RSS summed over a process and its descendants."""

    def __init__(self, root_pid: int, interval: float = 0.01) -> None:
        super().__init__(daemon=True)
        self.root = root_pid
        self.interval = interval
        self.peak_kb = 0
        self.peak_procs = 0
        self.stop_flag = threading.Event()

    def sample(self) -> bool:
        """One look at the tree; False once the root process is gone."""
        try:
            out = subprocess.run(["ps", "-axo", "pid=,ppid=,rss="], capture_output=True,
                                 text=True, timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            return False
        children: dict[int, list[int]] = {}
        rss: dict[int, int] = {}
        for line in out.splitlines():
            parts = line.split()
            if len(parts) != 3:
                continue
            pid, ppid, kb = map(int, parts)
            children.setdefault(ppid, []).append(pid)
            rss[pid] = kb
        if self.root not in rss:
            return False
        tree, stack = [], [self.root]
        while stack:
            pid = stack.pop()
            if pid in rss:
                tree.append(pid)
                stack.extend(children.get(pid, []))
        total = sum(rss[pid] for pid in tree)
        if total > self.peak_kb:
            self.peak_kb, self.peak_procs = total, len(tree)
        return True

    def run(self) -> None:
        while not self.stop_flag.is_set():
            if not self.sample() and self.peak_kb:
                break
            self.stop_flag.wait(self.interval)

    def stop(self) -> tuple[float, int]:
        self.stop_flag.set()
        self.join(timeout=2)
        self.sample()  # a daemon still running: one last look before it is stopped
        return self.peak_kb / 1024, self.peak_procs


# --------------------------------------------------------------------------------------
# Agents


def base_env(home: Path) -> dict:
    """A clean environment: no keys, settings or tokens from the user's own shell."""
    env = {key: os.environ[key] for key in ("PATH", "LANG", "TERM", "TMPDIR", "USER", "LOGNAME",
                                             "SHELL") if key in os.environ}
    env.update(HOME=str(home), NO_COLOR="1", CI="1")
    env.setdefault("LANG", "en_US.UTF-8")
    return env


class CliAgent:
    """An agent run as one command that answers the prompt and exits."""

    model = MODEL  # the name the agent is told; the mock answers whatever it is

    def __init__(self, name: str, binary: str) -> None:
        self.name = name
        self.binary = binary

    def available(self) -> bool:
        return shutil.which(self.binary) is not None

    def version(self) -> str:
        try:
            out = subprocess.run([self.binary, "--version"], capture_output=True, text=True,
                                 timeout=30)
            return (out.stdout or out.stderr).strip().splitlines()[0]
        except (OSError, subprocess.SubprocessError, IndexError):
            return "?"

    def prepare(self, home: Path, base_url: str) -> None:
        pass

    def command(self, home: Path, base_url: str, prompt: str) -> tuple[list[str], dict]:
        raise NotImplementedError

    def run(self, home: Path, project: Path, base_url: str, prompt: str) -> dict:
        cmd, env = self.command(home, base_url, prompt)
        started = time.time()
        proc = subprocess.Popen(cmd, cwd=project, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                start_new_session=True)
        sampler = TreeSampler(proc.pid)
        sampler.start()
        try:
            stdout, stderr = proc.communicate(timeout=TIMEOUT)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            stdout, stderr = proc.communicate()
        finished = time.time()
        peak_mb, procs = sampler.stop()
        _reap_group(proc.pid)
        return {"started": started, "finished": finished, "exit": proc.returncode,
                "output": stdout[-2000:], "stderr": stderr[-2000:], "peak_mb": peak_mb,
                "procs": procs}


def _reap_group(pgid: int) -> None:
    try:
        os.killpg(pgid, signal.SIGTERM)
    except (ProcessLookupError, PermissionError):
        pass


class ClaudeCode(CliAgent):
    model = "claude-sonnet-5-5"

    def __init__(self) -> None:
        super().__init__("claude", "claude")

    def command(self, home, base_url, prompt):
        env = base_env(home)
        env.update(CLAUDE_CONFIG_DIR=str(home / ".claude"), ANTHROPIC_BASE_URL=base_url,
                   ANTHROPIC_API_KEY="bench-key", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                   DISABLE_AUTOUPDATER="1", DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1")
        return [self.binary, "-p", prompt, "--model", self.model,
                "--dangerously-skip-permissions"], env


class Codex(CliAgent):
    model = "gpt-5.5"

    def __init__(self) -> None:
        super().__init__("codex", "codex")

    def prepare(self, home, base_url):
        root = home / ".codex"
        root.mkdir(parents=True, exist_ok=True)
        (root / "config.toml").write_text(
            f'model = "{self.model}"\nmodel_provider = "bench"\n'
            "check_for_update_on_startup = false\n\n"
            "[model_providers.bench]\n"
            'name = "bench"\n'
            f'base_url = "{base_url}/v1"\n'
            'wire_api = "responses"\n'
            'env_key = "BENCH_API_KEY"\n'
        )

    def command(self, home, base_url, prompt):
        env = base_env(home)
        env.update(CODEX_HOME=str(home / ".codex"), BENCH_API_KEY="bench-key")
        return [self.binary, "exec", "--skip-git-repo-check",
                "--dangerously-bypass-approvals-and-sandbox", "-m", self.model, prompt], env


class Pi(CliAgent):
    def __init__(self) -> None:
        super().__init__("pi", "pi")

    def prepare(self, home, base_url):
        root = home / ".pi" / "agent"
        root.mkdir(parents=True, exist_ok=True)
        (root / "models.json").write_text(json.dumps({"providers": {"bench": {
            "baseUrl": f"{base_url}/v1", "api": "openai-completions", "apiKey": "bench-key",
            "compat": {"supportsDeveloperRole": False, "supportsReasoningEffort": False},
            "models": [{"id": MODEL}]}}}, indent=2))

    def command(self, home, base_url, prompt):
        env = base_env(home)
        env.update(PI_CODING_AGENT_DIR=str(home / ".pi" / "agent"), PI_SKIP_VERSION_CHECK="1",
                   PI_TELEMETRY="0")
        return [self.binary, "-p", "--no-session", "--provider", "bench", "--model", MODEL,
                prompt], env


class OpenCode(CliAgent):
    def __init__(self) -> None:
        super().__init__("opencode", "opencode")

    def prepare(self, home, base_url):
        root = home / ".config" / "opencode"
        root.mkdir(parents=True, exist_ok=True)
        (root / "opencode.json").write_text(json.dumps({
            "$schema": "https://opencode.ai/config.json",
            "autoupdate": False, "share": "disabled", "model": f"bench/{MODEL}",
            "permission": {"edit": "allow", "bash": "allow", "webfetch": "allow"},
            "provider": {"bench": {"npm": "@ai-sdk/openai-compatible", "name": "Bench",
                                   "options": {"baseURL": f"{base_url}/v1",
                                               "apiKey": "bench-key"},
                                   "models": {MODEL: {"name": MODEL}}}},
        }, indent=2))

    def command(self, home, base_url, prompt):
        env = base_env(home)
        env.update(XDG_CONFIG_HOME=str(home / ".config"), XDG_DATA_HOME=str(home / ".local/share"),
                   XDG_CACHE_HOME=str(home / ".cache"), XDG_STATE_HOME=str(home / ".local/state"),
                   OPENCODE_DISABLE_AUTOUPDATE="1", OPENCODE_DISABLE_MODELS_FETCH="1",
                   OPENCODE_DISABLE_LSP_DOWNLOAD="1")
        return [self.binary, "run", "-m", f"bench/{MODEL}", prompt], env


class CodeBuddy(CliAgent):
    """CodeBuddy CLI (the engine behind WorkBuddy), pointed at the mock through a custom
    model in a throwaway `models.json`. CODEBUDDY_CONFIG_DIR keeps the user's `~/.codebuddy`
    (login, sessions, settings) untouched; a dummy CODEBUDDY_API_KEY stands in for the
    login in print mode, so no real account or backend is used."""

    def __init__(self) -> None:
        super().__init__("codebuddy", "codebuddy")

    def prepare(self, home, base_url):
        root = home / ".codebuddy"
        root.mkdir(parents=True, exist_ok=True)
        (root / "models.json").write_text(json.dumps({"models": [{
            "id": MODEL, "name": MODEL, "vendor": "bench", "apiKey": "bench-key",
            "url": f"{base_url}/v1/chat/completions", "supportsToolCall": True,
            "maxInputTokens": 128000, "maxOutputTokens": 4096}]}, indent=2))

    def command(self, home, base_url, prompt):
        env = base_env(home)
        env.update(CODEBUDDY_CONFIG_DIR=str(home / ".codebuddy"), CODEBUDDY_API_KEY="bench-key",
                   DISABLE_TELEMETRY="1", DISABLE_AUTOUPDATER="1")
        return [self.binary, "-p", prompt, "--model", MODEL, "--dangerously-skip-permissions",
                "--output-format", "json"], env


class D1vd:
    """The D1V daemon, driven over its socket the way the app drives it."""

    name = "d1vd"

    def __init__(self, binary: str) -> None:
        self.binary = binary

    def available(self) -> bool:
        return os.access(self.binary, os.X_OK)

    def version(self) -> str:
        out = subprocess.run([self.binary, "--version"], capture_output=True, text=True)
        return out.stdout.strip()

    def prepare(self, home, base_url):
        root = home / "d1v-local"
        root.mkdir(parents=True, exist_ok=True)
        (root / "providers.json").write_text(json.dumps({"default": "bench", "profiles": [{
            "id": "bench", "name": "Bench", "base_url": f"{base_url}/v1", "api_key": "bench-key",
            "protocol": "chat", "models": [MODEL]}]}))

    def run(self, home: Path, project: Path, base_url: str, prompt: str) -> dict:
        """Cold: start the daemon, create a session, send, wait for the turn to finish.
        Then a warm turn in a second session on the same daemon."""
        env = base_env(home)
        env.update(D1V_LOCAL_HOME=str(home / "d1v-local"), D1V_LOCAL_MODEL=MODEL,
                   RUST_LOG="warn")
        endpoint = subprocess.run([self.binary, "--print-endpoint"], env=env,
                                  capture_output=True, text=True).stdout.strip()
        started = time.time()
        proc = subprocess.Popen([self.binary], env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
                                start_new_session=True)
        sampler = TreeSampler(proc.pid)
        sampler.start()
        result: dict = {"started": started, "exit": None, "output": "", "stderr": ""}
        try:
            client = RpcClient.connect(endpoint, deadline=started + 30)
            first = client.turn(str(project), prompt)
            result["finished"] = time.time()
            result["output"] = first
            warm_started = time.time()
            second = client.turn(str(project), prompt)
            result["warm"] = {"started": warm_started, "finished": time.time(), "output": second}
            result["exit"] = 0
            client.close()
        except Exception as error:  # noqa: BLE001 - reported in the results
            result["finished"] = time.time()
            result["exit"] = 1
            result["stderr"] = f"{type(error).__name__}: {error}"
        peak_mb, procs = sampler.stop()
        result["peak_mb"], result["procs"] = peak_mb, procs
        proc.send_signal(signal.SIGTERM)
        try:
            _, stderr = proc.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            _, stderr = proc.communicate()
        if result["exit"]:
            result["stderr"] += "\n" + (stderr or "")[-2000:]
        _reap_group(proc.pid)
        return result


class RpcClient:
    """JSON-RPC 2.0 over the daemon's Unix socket, one JSON object per line."""

    def __init__(self, sock: socket.socket) -> None:
        self.sock = sock
        self.buffer = b""
        self.next_id = 1
        self.notes: list[dict] = []

    @classmethod
    def connect(cls, path: str, deadline: float) -> "RpcClient":
        while True:
            try:
                sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                sock.connect(path)
                break
            except OSError:
                sock.close()
                if time.time() > deadline:
                    raise TimeoutError(f"daemon socket {path} did not open")
                time.sleep(0.005)
        sock.settimeout(TIMEOUT)
        client = cls(sock)
        client.call("hello", {"protocol": 1, "client": "agent-bench", "client_version": "1"})
        return client

    def read_frame(self) -> dict:
        while b"\n" not in self.buffer:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("daemon closed the connection")
            self.buffer += chunk
        line, self.buffer = self.buffer.split(b"\n", 1)
        return json.loads(line)

    def call(self, method: str, params: dict) -> dict:
        request_id = self.next_id
        self.next_id += 1
        frame = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
        self.sock.sendall((json.dumps(frame) + "\n").encode())
        while True:
            reply = self.read_frame()
            if "method" in reply:
                self.notes.append(reply)
                continue
            if reply.get("id") != request_id:
                continue
            if reply.get("error"):
                raise RuntimeError(f"{method}: {reply['error']}")
            return reply.get("result")

    def turn(self, cwd: str, prompt: str) -> str:
        session = self.call("sessions.create", {"cwd": cwd, "provider": "bench", "model": MODEL,
                                                "preset": "full_access"})
        session_id = session["id"]
        self.call("events.subscribe", {"session_id": session_id})
        self.call("sessions.send", {"session_id": session_id, "text": prompt})
        text = []
        pending, self.notes = self.notes, []
        while True:
            note = pending.pop(0) if pending else self.read_frame()
            if note.get("method") != "event":
                continue
            event = note.get("params") or {}
            if event.get("session_id") not in (None, session_id):
                continue
            kind = event.get("type")
            if kind in ("assistant_message", "message"):
                text.append(json.dumps(event)[:400])
            if kind == "turn_finished":
                outcome = event.get("outcome")
                if outcome not in (None, "completed"):
                    raise RuntimeError(f"turn finished with outcome {outcome}")
                return "\n".join(text)

    def close(self) -> None:
        self.sock.close()


# --------------------------------------------------------------------------------------
# Measuring


def requests_between(base_url: str, start: float, end: float, slack: float = 0.5) -> list[dict]:
    with urllib.request.urlopen(f"{base_url}/_bench/requests", timeout=10) as response:
        record = json.load(response)["requests"]
    return [entry for entry in record if start - 0.001 <= entry["t"] <= end + slack]


def reset(base_url: str, scenario: str, command: str | None = None,
          tool_args: dict | None = None) -> None:
    body = {"scenario": scenario, "command": command, "tool_args": tool_args or {}}
    request = urllib.request.Request(f"{base_url}/_bench/reset", method="POST",
                                     data=json.dumps(body).encode(),
                                     headers={"content-type": "application/json"})
    urllib.request.urlopen(request, timeout=10).read()


def summarize_requests(requests: list[dict], started: float) -> dict:
    model_calls = [r for r in requests if r["api"] in ("chat", "responses", "anthropic")]
    # Requests that offer tools are the agent loop; the rest are side requests (titles,
    # summaries, warm-ups), which may also arrive late from an earlier session.
    loop = [r for r in model_calls if r.get("tools")]
    main = loop[0] if loop else (max(model_calls, key=lambda r: r["bytes"]) if model_calls
                                 else None)
    timed = loop or model_calls
    return {
        "first_request_ms": (min(r["t"] for r in timed) - started) * 1000 if timed else None,
        "model_requests": len(loop),
        "side_requests": len(model_calls) - len(loop),
        "other_requests": len(requests) - len(model_calls),
        "request_bytes_total": sum(r["bytes"] for r in model_calls),
        "main_request_bytes": main and main["bytes"],
        "main_system_chars": main and main.get("system_chars"),
        "main_tools": main and main.get("tools"),
        "main_tool_bytes": main and main.get("tool_bytes"),
        "tool_calls": sum(1 for r in model_calls if r.get("reply") == "tool"),
        "tool_results": sum(1 for r in loop if r.get("has_tool_result")),
        "tool_names": main and main.get("tool_names"),
    }


def measure(agent, home: Path, project: Path, base_url: str, scenario: str) -> list[dict]:
    reset(base_url, scenario)
    raw = agent.run(home, project, base_url, PROMPTS[scenario])
    ok_text = "bench-ok"
    rows = []
    if "warm" in raw:
        reqs = requests_between(base_url, raw["started"], raw["warm"]["started"], 0)
    else:
        reqs = requests_between(base_url, raw["started"], raw["finished"])
    summary = summarize_requests(reqs, raw["started"])
    rows.append(dict(summary, agent=agent.name, scenario=scenario,
                     total_ms=(raw["finished"] - raw["started"]) * 1000,
                     peak_mb=raw["peak_mb"], procs=raw["procs"], exit=raw["exit"],
                     ok=raw["exit"] == 0 and (scenario != "tool" or summary["tool_results"] >= 1),
                     answered=ok_text in raw.get("output", "") or summary["model_requests"] > 0,
                     stderr=(raw.get("stderr") or "")[-600:]))
    if "warm" in raw:
        warm = raw["warm"]
        reqs = requests_between(base_url, warm["started"], warm["finished"])
        summary = summarize_requests(reqs, warm["started"])
        rows.append(dict(summary, agent=f"{agent.name} (warm)", scenario=scenario,
                         total_ms=(warm["finished"] - warm["started"]) * 1000,
                         peak_mb=raw["peak_mb"], procs=raw["procs"], exit=0,
                         ok=scenario != "tool" or summary["tool_results"] >= 1, answered=True,
                         stderr=""))
    return rows


def median(values):
    values = [v for v in values if v is not None]
    return statistics.median(values) if values else None


def fmt(value, digits=0):
    if value is None:
        return "-"
    if isinstance(value, float):
        return f"{value:,.{digits}f}"
    return f"{value:,}"


def report(rows: list[dict], versions: dict, runs: int) -> str:
    lines = [
        "# Agent benchmark (scripted local model)",
        "",
        f"- Date: {dt.datetime.now().isoformat(timespec='seconds')}",
        f"- Machine: {machine()}",
        f"- Runs per cell: {runs} after one warm-up run; medians shown",
        "- Versions: " + ", ".join(f"{name} {version}" for name, version in versions.items()),
        "- Tokens are estimated as request bytes / 4.",
        "",
    ]
    for scenario in ("text", "tool"):
        cells = [r for r in rows if r["scenario"] == scenario]
        if not cells:
            continue
        lines += [f"## Scenario: {scenario} — {PROMPTS[scenario]}", "",
                  "| Agent | OK | Total ms | First request ms | Loop + side requests | Main request "
                  "bytes (~tokens) | System chars | Tools | Tool defs bytes | Peak memory MB "
                  "(processes) |",
                  "|---|---|---|---|---|---|---|---|---|---|"]
        for agent in dict.fromkeys(r["agent"] for r in cells):
            mine = [r for r in cells if r["agent"] == agent]
            ok = sum(1 for r in mine if r["ok"])
            main_bytes = median([r["main_request_bytes"] for r in mine])
            lines.append(
                f"| {agent} | {ok}/{len(mine)} | {fmt(median([r['total_ms'] for r in mine]))} | "
                f"{fmt(median([r['first_request_ms'] for r in mine]))} | "
                f"{fmt(median([r['model_requests'] for r in mine]))} + "
                f"{fmt(median([r['side_requests'] for r in mine]))} | "
                f"{fmt(main_bytes)} (~{fmt(main_bytes and int(main_bytes / 4))}) | "
                f"{fmt(median([r['main_system_chars'] for r in mine]))} | "
                f"{fmt(median([r['main_tools'] for r in mine]))} | "
                f"{fmt(median([r['main_tool_bytes'] for r in mine]))} | "
                f"{fmt(median([r['peak_mb'] for r in mine]), 1)} "
                f"({fmt(median([r['procs'] for r in mine]))}) |")
        lines.append("")
    lines += ["`(warm)`: a second turn on the already running daemon (what the app pays per "
              "message); memory is the daemon's peak over both turns.", ""]
    return "\n".join(lines)


def machine() -> str:
    try:
        chip = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True,
                              text=True).stdout.strip()
        mem = int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True,
                                 text=True).stdout) // 2**30
        return f"{chip}, {mem} GB, macOS {platform.mac_ver()[0]}"
    except (OSError, ValueError):
        return platform.platform()


def make_project(root: Path) -> Path:
    project = root / "project"
    project.mkdir(parents=True, exist_ok=True)
    (project / "README.md").write_text("# bench project\n\nA tiny project for agent benchmarks.\n")
    (project / "main.py").write_text('print("hello")\n')
    if not (project / ".git").exists():
        subprocess.run(["git", "init", "-q"], cwd=project, check=False)
    return project


def startup_cases(d1vd: str) -> list[tuple[str, list[str]]]:
    """(label, command) for the startup-only table; cases whose binary is missing are skipped
    by the caller. `codex native` is the platform binary inside the npm package."""
    cases = [("d1vd (Rust)", [d1vd, "--version"])]
    for label, binary in (("claude code", "claude"), ("codex", "codex")):
        cases.append((label, [binary, "--version"]))
    codex = shutil.which("codex")
    if codex:
        package = Path(os.path.realpath(codex)).parent.parent
        for native in package.glob("node_modules/@openai/codex-darwin-arm64/vendor/*/bin/codex"):
            cases.append(("codex native", [str(native), "--version"]))
            break
    for label, binary in (("pi", "pi"), ("opencode", "opencode"), ("codebuddy", "codebuddy")):
        cases.append((label, [binary, "--version"]))
    return cases


def startup_only(runs: int, d1vd: str, out: str | None) -> None:
    """Cold start of `<agent> --version`: wall time and peak RSS (wait4 rusage) of the
    process tree it spawned, median over `runs` after one warm-up. Not a model run."""
    rows = []
    for name, cmd in startup_cases(d1vd):
        if shutil.which(cmd[0]) is None and not os.access(cmd[0], os.X_OK):
            print(f"skip {name}: not installed", flush=True)
            continue
        times, peaks = [], []
        for index in range(runs + 1):
            started = time.perf_counter()
            pid = os.posix_spawnp(cmd[0], cmd, os.environ, file_actions=[
                (os.POSIX_SPAWN_OPEN, 1, os.devnull, os.O_WRONLY, 0),
                (os.POSIX_SPAWN_OPEN, 2, os.devnull, os.O_WRONLY, 0)])
            _, _, usage = os.wait4(pid, 0)
            elapsed = (time.perf_counter() - started) * 1000
            if index:  # the first run is a warm-up
                times.append(elapsed)
                peaks.append(usage.ru_maxrss / 1048576)  # bytes on macOS
        ordered = sorted(times)
        rows.append({"agent": name, "median_ms": statistics.median(times),
                     "p90_ms": ordered[max(0, int(len(ordered) * 0.9) - 1)],
                     "peak_mb": statistics.median(peaks), "runs": runs})
    lines = ["# Agent startup (`--version`, cold process)", "",
             f"- Date: {dt.datetime.now().isoformat(timespec='seconds')}",
             f"- Machine: {machine()}", f"- Runs: {runs} after one warm-up; medians", "",
             "| Agent | Median ms | p90 ms | Peak RSS MB |", "|---|---|---|---|"]
    lines += [f"| {r['agent']} | {fmt(r['median_ms'], 1)} | {fmt(r['p90_ms'], 1)} | "
              f"{fmt(r['peak_mb'], 1)} |" for r in rows]
    text = "\n".join(lines) + "\n"
    print(text)
    if out:
        folder = Path(out)
        folder.mkdir(parents=True, exist_ok=True)
        (folder / "startup.json").write_text(json.dumps({"machine": machine(), "rows": rows},
                                                        indent=2))
        (folder / "startup.md").write_text(text)


def main() -> None:
    parser = argparse.ArgumentParser(description="Compare coding agents against a local "
                                     "scripted model.")
    parser.add_argument("--agents", default="d1vd,claude,codex,pi,opencode,codebuddy")
    parser.add_argument("--scenarios", default="text,tool")
    parser.add_argument("--runs", type=int, default=None, help="measured runs (default 5; "
                        "10 with --startup-only)")
    parser.add_argument("--d1vd", default=os.environ.get("D1VD_BIN", DEFAULT_D1VD))
    parser.add_argument("--out", default=None, help="results folder (default: a temp folder)")
    parser.add_argument("--startup-only", action="store_true",
                        help="only measure cold start of `--version` (median of --runs, default "
                        "10) for every agent; no mock model, nothing else runs")
    args = parser.parse_args()
    if args.startup_only:
        startup_only(args.runs or 10, args.d1vd, args.out)
        return

    args.runs = args.runs or 5
    catalog = {"d1vd": D1vd(args.d1vd), "claude": ClaudeCode(), "codex": Codex(), "pi": Pi(),
               "opencode": OpenCode(), "codebuddy": CodeBuddy()}
    wanted = [name.strip() for name in args.agents.split(",") if name.strip()]
    scenarios = [name.strip() for name in args.scenarios.split(",") if name.strip()]
    out = Path(args.out or tempfile.mkdtemp(prefix="agent-bench-"))
    out.mkdir(parents=True, exist_ok=True)
    work = out / "work"
    project = make_project(work)

    server = mock_model.serve(0)
    base_url = f"http://127.0.0.1:{server.server_address[1]}"
    rows: list[dict] = []
    versions: dict = {}
    for name in wanted:
        agent = catalog.get(name)
        if agent is None or not agent.available():
            print(f"skip {name}: not installed", flush=True)
            continue
        versions[name] = agent.version()
        home = work / "homes" / name
        home.mkdir(parents=True, exist_ok=True)
        agent.prepare(home, base_url)
        for scenario in scenarios:
            measure(agent, home, project, base_url, scenario)  # warm-up: caches, first-run setup
            for index in range(args.runs):
                for row in measure(agent, home, project, base_url, scenario):
                    row["run"] = index
                    rows.append(row)
                    print(f"{row['agent']:14s} {scenario:4s} #{index} ok={row['ok']} "
                          f"total={fmt(row['total_ms'])}ms first={fmt(row['first_request_ms'])}ms "
                          f"reqs={row['model_requests']}+{row['side_requests']} main={fmt(row['main_request_bytes'])}B "
                          f"tools={row['main_tools']} peak={fmt(row['peak_mb'], 1)}MB"
                          + ("" if row["ok"] else f"  stderr: {row['stderr'][-200:]!r}"),
                          flush=True)
    server.shutdown()
    (out / "results.json").write_text(json.dumps({"versions": versions, "machine": machine(),
                                                  "prompts": PROMPTS, "rows": rows}, indent=2))
    text = report(rows, versions, args.runs)
    (out / "report.md").write_text(text)
    print()
    print(text)
    print(f"results: {out}/results.json, {out}/report.md")


if __name__ == "__main__":
    main()
