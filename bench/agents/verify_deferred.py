"""Check that real models use the deferred tools (`more_tools`) correctly.

Starts d1vd on a throwaway home, points it at an OpenAI-compatible endpoint, gives each
model tasks that need a deferred tool, and prints the tool calls it made, in order.

The key comes from the environment and is written only into the throwaway home, which
is deleted at the end:

    D1V_BENCH_KEY=...  [D1V_BENCH_URL=https://pai.d1v.ai/v1]  \\
      python3 bench/agents/verify_deferred.py [--models a,b] [--d1vd path] [--runs 2]

Without --models, the models the public PAI catalog marks `free` are used, so a run
costs nothing.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run  # noqa: E402

CASES = {
    "sessions": ("Use your tools to list the other agent sessions on this computer, then tell "
                 "me how many there are.", "sessions_list"),
    "task": ("Start `sleep 300` as a background shell task, then stop that task with the "
             "task_stop tool, and tell me it is stopped.", "task_stop"),
}


def free_models(base_url: str) -> list[str]:
    origin = base_url.rstrip("/").removesuffix("/v1")
    request = urllib.request.Request(f"{origin}/api/public/models",
                                     headers={"user-agent": "agent-bench/1"})
    with urllib.request.urlopen(request, timeout=20) as response:
        data = json.load(response)
    items = data if isinstance(data, list) else data.get("data") or data.get("models") or []
    return [m["id"] for m in items if m.get("free") and "chat" in (m.get("apis") or ["chat"])]


def collect(client: run.RpcClient, session_id: str) -> list[str]:
    """Tool names called in the finished turn, in order."""
    calls: list[str] = []
    while True:
        note = client.read_frame()
        if note.get("method") != "event":
            continue
        event = note.get("params") or {}
        if event.get("session_id") not in (None, session_id):
            continue
        if event.get("type") == "tool_call":
            calls.append(event.get("name", "?"))
        if event.get("type") == "turn_finished":
            calls.append(f"[{event.get('outcome')}]")
            return calls


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--models", default="")
    parser.add_argument("--d1vd", default=str(HERE.parents[1] / "target/debug/d1vd"))
    parser.add_argument("--runs", type=int, default=2)
    args = parser.parse_args()
    key = os.environ.get("D1V_BENCH_KEY")
    if not key:
        sys.exit("set D1V_BENCH_KEY (and optionally D1V_BENCH_URL) first")
    base_url = os.environ.get("D1V_BENCH_URL", "https://pai.d1v.ai/v1")
    models = [m for m in args.models.split(",") if m] or free_models(base_url)
    print("models:", ", ".join(models), flush=True)

    work = Path(tempfile.mkdtemp(prefix="verify-deferred-"))
    try:
        home = work / "home"
        root = home / "d1v-local"
        root.mkdir(parents=True)
        (root / "providers.json").write_text(json.dumps({"default": "bench", "profiles": [{
            "id": "bench", "name": "Bench", "base_url": base_url, "api_key": key,
            "protocol": "chat", "models": models}]}))
        (root / "providers.json").chmod(0o600)
        project = run.make_project(work)
        env = run.base_env(home)
        env.update(D1V_LOCAL_HOME=str(root), RUST_LOG="warn")
        endpoint = subprocess.run([args.d1vd, "--print-endpoint"], env=env, capture_output=True,
                                  text=True).stdout.strip()
        proc = subprocess.Popen([args.d1vd], env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                start_new_session=True)
        try:
            client = run.RpcClient.connect(endpoint, deadline=time.time() + 30)
            client.sock.settimeout(60)
            rows = []
            for model in models:
                for case, (prompt, wanted) in CASES.items():
                    for index in range(args.runs):
                        session = client.call("sessions.create", {
                            "cwd": str(project), "provider": "bench", "model": model,
                            "preset": "full_access"})
                        sid = session["id"]
                        client.call("events.subscribe", {"session_id": sid})
                        client.call("sessions.send", {"session_id": sid, "text": prompt})
                        try:
                            calls = collect(client, sid)
                        except Exception as error:  # noqa: BLE001
                            calls = [f"[error {type(error).__name__}]"]
                        lookup = "more_tools" in calls and wanted in calls and \
                            calls.index("more_tools") < calls.index(wanted)
                        direct = wanted in calls and "more_tools" not in calls
                        verdict = "lookup+call" if lookup else "direct call" if direct else \
                            "NOT USED"
                        rows.append((model, case, verdict))
                        print(f"{model:48s} {case:9s} #{index} {verdict:12s} {' > '.join(calls)}",
                              flush=True)
            print()
            for model in models:
                mine = [r for r in rows if r[0] == model]
                ok = sum(1 for r in mine if r[2] != "NOT USED")
                print(f"{model:48s} reached the deferred tool in {ok}/{len(mine)} runs")
        finally:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
