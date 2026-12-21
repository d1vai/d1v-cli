# Desktop app benchmark

Compares the native D1V macOS app with Claude, ChatGPT, WorkBuddy (and WorkBuddy AI) and
OpenCode desktop on one Mac: install size, cold launch time, and steady memory and CPU.

```bash
# Safe default: read-only look at whatever is running now, nothing is quit or launched
# except D1V / WorkBuddy / WorkBuddy AI / OpenCode when they are not running.
python3 bench/desktop/run.py --out /tmp/desktop-bench

# Cold launches (median of 3) for the apps the script may launch. Quit them yourself
# first (Cmd+Q); the script will not. --quit-launched closes each one after measuring so
# the next app starts on an idle machine.
python3 bench/desktop/run.py --apps d1v,opencode,workbuddy,workbuddy-ai --runs 3 --quit-launched --out /tmp/desktop-bench

# Quick smoke test of the steady-state path only (no launch, short windows)
python3 bench/desktop/run.py --settle 0 --cpu-window 5 --out /tmp/desktop-smoke
```

Python 3.9+ standard library, plus `swiftc` (Command Line Tools) for the window helper,
which is compiled into the output folder on first use. macOS arm64.

## Safety

- An app that is already running is never quit, killed or relaunched. The script
  measures the running instance (memory, CPU, processes, windows) and says "cold launch
  skipped: the app was already running". `--allow-quit` overrides this: the app is asked
  to quit with AppleScript (never a signal) and launched again. It also lets the script
  launch Claude and ChatGPT. Only pass it when you do not need those apps, and never
  from inside a session that one of them hosts.
- Without `--allow-quit` only D1V, WorkBuddy, WorkBuddy AI and OpenCode are launched, and
  only when they are not running.
- The script never types or clicks in an app, and has no `pkill` or `killall`.
- Apps the script launched stay open unless `--quit-launched`.

## What is measured

| Measure | How |
|---|---|
| Install size | `du -sk` of the bundle, and the size of the main executable in `Contents/MacOS`. Electron apps have a tiny main executable (the code is in the framework), so compare the bundle. |
| Cold launch | `open <bundle>` to the first on-screen window of a process inside the bundle: a normal window (layer 0, visible) of at least 200x150 points, found by `winpoll` (Swift) polling `CGWindowListCopyWindowInfo` every 5 ms. Includes the cost of `open` itself (a few ms) and any splash window. The disk cache is warm after the first ever launch, so this is a process-cold launch, not a launch after reboot. |
| Memory | `--settle` seconds (30) after `open` (immediately for an already running app): sum of `footprint` over the app's processes. |
| Idle CPU | CPU time those processes used over the next `--cpu-window` seconds (30), as a percentage of one core. Processes that appear during the window count from zero; ones that exit are lost. |
| Processes, windows | Count of the app's processes and of its on-screen windows at that moment. |

The app's processes are every process whose executable is inside the `.app` (Electron
helpers, XPC services, bundled agents and CLIs, whoever started them), plus the system
`com.apple.WebKit.*` processes macOS charges to one of them (WKWebView apps render
there). Things the app started from outside its bundle (a terminal shell, a user project,
or an agent such as the `claude` binary under Application Support) are the user's workload
and are excluded; the report shows how many as "External children".

## Comparing like with like

"One empty window": the script cannot click or type, so it cannot open a new
conversation. Before a steady-state run of an app that is already open, put it on one new
or empty conversation window with nothing running, and close extra windows; the
`Windows` column shows what was open. Apps the script launches open in their own default
state, which may restore the last conversation or window. Treat memory of an already
running app (days of uptime, long histories, agents in progress) as an upper bound, not a
cold-start figure.

Close other heavy work while measuring; a notarization, build or indexing job running on
the same machine makes launch time and CPU noisy.

## Output

`<out>/desktop-report.md` (tables, with versions from `CFBundleShortVersionString` and the
machine) and `<out>/desktop-results.json` (every run, per-app notes, bundle id, build
number, settings used). `<out>/winpoll` is the compiled helper.

`winpoll` can be used on its own: `winpoll count /Applications/D1V.app` prints the window
count and pids; `winpoll wait <bundle> <seconds>` prints `ready`, then JSON with the epoch
time of the first window.
