"""Compare desktop apps on one Mac: install size, cold launch time, steady memory and CPU.

Apps: the native D1V app, Claude, ChatGPT, WorkBuddy (two builds) and OpenCode desktop.

    python3 bench/desktop/run.py --out /tmp/desktop-bench                  # safe default
    python3 bench/desktop/run.py --apps d1v,opencode --runs 3 --quit-launched

SAFETY. Nothing here quits, kills or relaunches an app that is already running unless
`--allow-quit` is passed; with it, an app that is running is asked to quit (AppleScript
`quit`, never a signal) and launched again for a cold measurement. Without it, a running
app only gets a steady-state look at the instance that is already running. Only D1V,
WorkBuddy, WorkBuddy AI and OpenCode are launched when they are not running; Claude and
ChatGPT are never launched without `--allow-quit`. Apps the script launched are left
running unless `--quit-launched`. The script never types or clicks in an app and has no
pkill/killall.

What is measured, per app:
- install size: `du -sk` of the bundle, and the size of its main executable
- cold launch: `open` to the first on-screen window of a process inside the bundle
  (a normal window of at least 200x150 points, found by the `winpoll` Swift helper that
  polls CGWindowListCopyWindowInfo every 5 ms). The disk cache is warm after the first
  ever launch, so this is a "process cold" launch, not a freshly booted one.
- steady state, `--settle` seconds (30) after the `open` (or right away for an app that
  was already running): sum of `footprint` over the app's processes, then CPU time used by
  them over `--cpu-window` seconds (30) as a percentage of one core, plus process and
  window counts.

The app's processes are every process whose executable lies inside the .app bundle
(helpers, XPC services and bundled CLIs, whoever started them), plus the system WebKit
processes (com.apple.WebKit.*) that macOS charges to one of them. Processes outside the
bundle that descend from it (a shell, a user project, an agent such as the `claude`
binary under Application Support) are the user's workload, not the app; they are counted
as "external children" and left out of the totals.

Python 3.9+, standard library, plus swiftc for the helper (compiled on first use).
"""

from __future__ import annotations

import argparse
import ctypes
import datetime as dt
import json
import os
import platform
import plistlib
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent

APPS = {
    "d1v": ("D1V", "/Applications/D1V.app", True),
    "claude": ("Claude", "/Applications/Claude.app", False),
    "chatgpt": ("ChatGPT", "/Applications/ChatGPT.app", False),
    "workbuddy": ("WorkBuddy", "/Applications/WorkBuddy.app", True),
    "workbuddy-ai": ("WorkBuddy AI", "/Applications/WorkBuddy AI.app", True),
    "opencode": ("OpenCode", "/Applications/OpenCode.app", True),
}


# --------------------------------------------------------------------------------------
# Process helpers


def run(cmd: list[str], timeout: float = 60) -> str:
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


def processes() -> list[tuple[int, int, str]]:
    """(pid, ppid, executable path) of every process."""
    rows = []
    for line in run(["ps", "-axo", "pid=,ppid=,comm="]).splitlines():
        parts = line.strip().split(None, 2)
        if len(parts) == 3 and parts[0].isdigit() and parts[1].isdigit():
            rows.append((int(parts[0]), int(parts[1]), parts[2]))
    return rows


def responsible_pid(pid: int) -> int:
    """The process macOS charges `pid` to (private libSystem call; -1 when unavailable)."""
    try:
        call = ctypes.CDLL(None).responsibility_get_pid_responsible_for_pid
        call.restype, call.argtypes = ctypes.c_int, [ctypes.c_int]
        return call(pid)
    except (OSError, AttributeError):
        return -1


def app_tree(bundle: str) -> tuple[list[int], int]:
    """(pids of the app, count of external descendants). The app is every process whose
    executable is inside the bundle, plus the system WebKit web-content/network/GPU
    processes that macOS charges to one of those (a WKWebView app renders in them)."""
    table = processes()
    inside = {pid for pid, _, comm in table if comm.startswith(bundle + "/")}
    if inside:
        inside |= {pid for pid, _, comm in table if "com.apple.WebKit." in comm
                   and responsible_pid(pid) in inside}
    children: dict[int, list[int]] = {}
    for pid, ppid, _ in table:
        children.setdefault(ppid, []).append(pid)
    external, stack = set(), list(inside)
    while stack:
        for child in children.get(stack.pop(), []):
            if child not in inside and child not in external:
                external.add(child)
                stack.append(child)
    return sorted(inside), len(external)


def cpu_seconds(pids: list[int]) -> dict[int, float]:
    """Accumulated CPU time per pid (ps `time`: [[d-]h:]m:s.cc)."""
    wanted, out = set(pids), {}
    for line in run(["ps", "-axo", "pid=,time="]).splitlines():
        parts = line.split()
        if len(parts) != 2 or not parts[0].isdigit() or int(parts[0]) not in wanted:
            continue
        text, days = parts[1], 0.0
        if "-" in text:
            day, text = text.split("-", 1)
            days = float(day)
        seconds = 0.0
        for piece in text.split(":"):
            seconds = seconds * 60 + float(piece)
        out[int(parts[0])] = days * 86400 + seconds
    return out


def footprint_mb(pids: list[int]) -> tuple[float, int]:
    """Sum of per-process `footprint` in MB, and how many processes could not be read."""
    if not pids:
        return 0.0, 0
    with tempfile.TemporaryDirectory() as folder:
        target = Path(folder) / "fp.json"
        cmd = ["footprint", "--noCategories", "-j", str(target)]
        for pid in pids:
            cmd += ["-p", str(pid)]
        run(cmd, timeout=120)
        try:
            data = json.loads(target.read_text())
        except (OSError, ValueError):
            return 0.0, len(pids)
    total = sum(entry.get("footprint", 0) for entry in data.get("processes", []))
    return total / 1048576, len(pids) - len(data.get("processes", []))


def etime(pid: int) -> str:
    return run(["ps", "-o", "etime=", "-p", str(pid)]).strip()


# --------------------------------------------------------------------------------------
# Static facts


def machine() -> str:
    try:
        chip = run(["sysctl", "-n", "machdep.cpu.brand_string"]).strip()
        mem = int(run(["sysctl", "-n", "hw.memsize"])) // 2**30
        return f"{chip}, {mem} GB, macOS {platform.mac_ver()[0]}"
    except ValueError:
        return platform.platform()


def bundle_facts(bundle: str) -> dict:
    try:
        with open(f"{bundle}/Contents/Info.plist", "rb") as handle:
            info = plistlib.load(handle)
    except (OSError, ValueError):
        return {"installed": False}
    executable = Path(bundle) / "Contents/MacOS" / info.get("CFBundleExecutable", "")
    du = run(["du", "-sk", bundle], timeout=300).split()
    return {
        "installed": True,
        "version": info.get("CFBundleShortVersionString", "?"),
        "build": info.get("CFBundleVersion", "?"),
        "bundle_id": info.get("CFBundleIdentifier", "?"),
        "bundle_mb": int(du[0]) / 1024 if du and du[0].isdigit() else None,
        "executable": str(executable),
        "executable_mb": executable.stat().st_size / 1048576 if executable.exists() else None,
    }


def build_helper(out: Path) -> Path:
    source, binary = HERE / "winpoll.swift", out / "winpoll"
    if not binary.exists() or binary.stat().st_mtime < source.stat().st_mtime:
        out.mkdir(parents=True, exist_ok=True)
        result = subprocess.run(["swiftc", "-O", str(source), "-o", str(binary)],
                                capture_output=True, text=True)
        if result.returncode:
            sys.exit(f"swiftc failed:\n{result.stderr}")
    return binary


def window_count(helper: Path, bundle: str) -> int:
    try:
        return json.loads(run([str(helper), "count", bundle], timeout=10))["windows"]
    except (ValueError, KeyError):
        return -1


# --------------------------------------------------------------------------------------
# Launch and quit


def quit_app(bundle_id: str, bundle: str, wait: float = 30) -> bool:
    """Ask the app to quit through AppleScript and wait for it to go. Never signals it."""
    run(["osascript", "-e", f'tell application id "{bundle_id}" to quit'], timeout=30)
    deadline = time.time() + wait
    while time.time() < deadline:
        if not app_tree(bundle)[0]:
            return True
        time.sleep(0.5)
    return False


def cold_launch(helper: Path, bundle: str, timeout: float) -> dict:
    """`open` the app and wait for its first window. Returns launch_ms (or an error)."""
    poller = subprocess.Popen([str(helper), "wait", bundle, str(timeout)],
                              stdout=subprocess.PIPE, text=True)
    if poller.stdout.readline().strip() != "ready":
        return {"error": "window poller did not start"}
    started = time.time()
    opened = subprocess.run(["open", bundle], capture_output=True, text=True)
    if opened.returncode:
        poller.kill()
        return {"error": f"open failed: {opened.stderr.strip()}"}
    try:
        reply = json.loads(poller.stdout.readline())
    except ValueError:
        return {"error": "no window poller reply"}
    poller.wait(timeout=5)
    if not reply.get("found"):
        return {"error": f"no window within {timeout:.0f} s"}
    return {"launch_ms": (reply["time"] - started) * 1000, "started": started,
            "window": f"{reply['width']:.0f}x{reply['height']:.0f}"}


def steady(bundle: str, helper: Path, cpu_window: float) -> dict:
    """Footprint over the app's processes, then CPU over `cpu_window` seconds."""
    pids, external = app_tree(bundle)
    if not pids:
        return {"error": "app has no running processes"}
    before = cpu_seconds(pids)
    mb, unreadable = footprint_mb(pids)
    mark = time.time()
    time.sleep(max(0.0, cpu_window))
    elapsed = time.time() - mark
    after_pids, _ = app_tree(bundle)
    after = cpu_seconds(after_pids)
    # Processes that appeared during the window count from zero; ones that left are lost.
    used = sum(max(0.0, after[pid] - before.get(pid, 0.0)) for pid in after)
    return {"footprint_mb": mb, "processes": len(pids), "unreadable": unreadable,
            "external_children": external, "cpu_percent": used / elapsed * 100,
            "cpu_window_s": elapsed, "windows": window_count(helper, bundle)}


# --------------------------------------------------------------------------------------
# One app


def measure_app(key: str, args, helper: Path) -> dict:
    name, bundle, launchable = APPS[key]
    result: dict = {"key": key, "name": name, "bundle": bundle, **bundle_facts(bundle)}
    notes: list[str] = []
    result["notes"] = notes
    if not result["installed"]:
        notes.append("not installed")
        return result
    runs: list[dict] = []
    result["runs"] = runs
    running = bool(app_tree(bundle)[0])
    may_launch = launchable or args.allow_quit

    if running and not args.allow_quit:
        pids, _ = app_tree(bundle)
        notes.append("cold launch skipped: the app was already running (pass --allow-quit to "
                     "quit it and relaunch)")
        result["uptime"] = etime(pids[0])
        print(f"{name}: already running, steady-state only", flush=True)
        runs.append(steady(bundle, helper, args.cpu_window))
        return result
    if not running and not may_launch:
        notes.append("not running, and this app is only launched with --allow-quit; skipped")
        return result

    count = args.runs
    for index in range(count):
        if app_tree(bundle)[0]:  # a leftover of our own previous run, or --allow-quit
            print(f"{name}: quitting the running app for a cold launch", flush=True)
            if not quit_app(result["bundle_id"], bundle):
                notes.append("could not quit the app cleanly; left running, no cold launch")
                break
        print(f"{name}: cold launch {index + 1}/{count}", flush=True)
        launch = cold_launch(helper, bundle, args.launch_timeout)
        if "error" in launch:
            runs.append(launch)
            break
        wait = launch["started"] + args.settle - time.time()
        if wait > 0:
            time.sleep(wait)
        measured = steady(bundle, helper, args.cpu_window)
        runs.append({**launch, **measured})
        if args.quit_launched:
            if not quit_app(result["bundle_id"], bundle):
                notes.append("could not quit the app cleanly after measuring; left running")
                break
    if not args.quit_launched and runs:
        notes.append("app left running (launched by this script; --quit-launched to close)")
    return result


# --------------------------------------------------------------------------------------
# Report


def median(values):
    values = [v for v in values if v is not None]
    return statistics.median(values) if values else None


def cell(value, digits=0, suffix=""):
    return "-" if value is None else f"{value:,.{digits}f}{suffix}"


def report(results: list[dict], args) -> str:
    lines = ["# Desktop app benchmark", "",
             f"- Date: {dt.datetime.now().isoformat(timespec='seconds')}",
             f"- Machine: {machine()}",
             f"- Settle {args.settle:g} s after launch, CPU window {args.cpu_window:g} s, "
             f"{args.runs} cold run(s) per app that is launched",
             "- Memory is the sum of `footprint` over every process whose executable is inside "
             "the .app bundle (plus system WebKit processes charged to it); processes the app started from outside the bundle are excluded.",
             "- CPU% is CPU time used by those processes over the window, as a percentage of "
             "one core.", "",
             "## Install size", "",
             "| App | Version | Bundle MB (du) | Main executable MB |", "|---|---|---|---|"]
    for r in results:
        if r["installed"]:
            lines.append(f"| {r['name']} | {r['version']} ({r['build']}) | "
                         f"{cell(r['bundle_mb'], 0)} | {cell(r['executable_mb'], 1)} |")
        else:
            lines.append(f"| {r['name']} | not installed | - | - |")
    lines += ["", "## Cold launch (`open` to first window)", "",
              "| App | Median ms | Runs | Window | Note |", "|---|---|---|---|---|"]
    for r in results:
        runs = [x for x in r.get("runs", []) if "launch_ms" in x]
        errors = [x["error"] for x in r.get("runs", []) if "error" in x]
        note = "; ".join(r["notes"] + errors)
        lines.append(f"| {r['name']} | {cell(median([x['launch_ms'] for x in runs]))} | "
                     f"{len(runs)} | {runs[0]['window'] if runs else '-'} | {note} |")
    lines += ["", "## Steady state", "",
              "| App | Footprint MB | vs D1V | Processes | CPU % (one core) | Windows | "
              "External children (excluded) |", "|---|---|---|---|---|---|---|"]
    d1v = next((median([x.get("footprint_mb") for x in r.get("runs", [])])
                for r in results if r["key"] == "d1v"), None)
    for r in results:
        runs = [x for x in r.get("runs", []) if "footprint_mb" in x]
        if not runs:
            lines.append(f"| {r['name']} | - | - | - | - | - | - |")
            continue
        mb = median([x["footprint_mb"] for x in runs])
        ratio = f"{mb / d1v:.1f}x" if d1v else "-"
        lines.append(f"| {r['name']} | {cell(mb)} | {ratio} | "
                     f"{cell(median([x['processes'] for x in runs]))} | "
                     f"{cell(median([x['cpu_percent'] for x in runs]), 1)} | "
                     f"{cell(median([x['windows'] for x in runs]))} | "
                     f"{cell(median([x['external_children'] for x in runs]))} |")
    lines += ["", "Compare memory only between apps showing one empty or new-conversation window "
              "(the `Windows` column is what was open). An app that was already running has "
              "its own history and uptime; only apps launched by the script are comparable "
              "cold starts.", ""]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--apps", default=",".join(APPS), help="comma list of: " + ", ".join(APPS))
    parser.add_argument("--runs", type=int, default=1, help="cold launches per app (default 1)")
    parser.add_argument("--settle", type=float, default=30,
                        help="seconds after launch before measuring (default 30)")
    parser.add_argument("--cpu-window", type=float, default=30,
                        help="seconds of the idle CPU measurement (default 30)")
    parser.add_argument("--launch-timeout", type=float, default=60,
                        help="seconds to wait for a first window (default 60)")
    parser.add_argument("--quit-launched", action="store_true",
                        help="quit apps this script launched, after measuring (AppleScript "
                        "quit); needed for a fair cold launch of the next app")
    parser.add_argument("--allow-quit", action="store_true",
                        help="DANGEROUS: also quit apps that are already running (and launch "
                        "Claude/ChatGPT) to measure a cold launch")
    parser.add_argument("--out", default=None, help="results folder (default: a temp folder)")
    args = parser.parse_args()

    keys = [k.strip() for k in args.apps.split(",") if k.strip()]
    unknown = [k for k in keys if k not in APPS]
    if unknown:
        sys.exit(f"unknown apps: {', '.join(unknown)}")
    out = Path(args.out or tempfile.mkdtemp(prefix="desktop-bench-"))
    out.mkdir(parents=True, exist_ok=True)
    helper = build_helper(out)

    results = [measure_app(key, args, helper) for key in keys]
    text = report(results, args)
    (out / "desktop-report.md").write_text(text)
    (out / "desktop-results.json").write_text(json.dumps(
        {"machine": machine(), "date": dt.datetime.now().isoformat(timespec="seconds"),
         "settings": {"settle": args.settle, "cpu_window": args.cpu_window, "runs": args.runs,
                      "allow_quit": args.allow_quit, "quit_launched": args.quit_launched},
         "apps": results}, indent=2))
    print()
    print(text)
    print(f"results: {out}/desktop-report.md, {out}/desktop-results.json")


if __name__ == "__main__":
    main()
