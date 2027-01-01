# Missing project folders in whole-agent sessions

- Goal: explain a missing working directory before starting or reusing a CLI.
- Background: moving a project left an idle Codex session pointing to a missing folder. Process startup reported a model or login error.
- Validators: @session-runtime-qa real daemon with a moved and restored folder, Codex integration tests, formatting and daemon tests.
- [x] Check the session folder before process reuse and on spawn failure. The new regression reproduced the incorrect sign-in error before the change. After the change cargo fmt --all --check passed, cargo test --locked -p d1v-daemon passed (263 passed, 3 ignored), and the final whole_codex run passed 8/8 including warm reuse and restoration. A new session in the replacement project completed a live Codex turn.
- Pre-commit verification passed with cargo test --workspace --locked (1104 passed, 4 ignored).
- The signed app still needs a future build to display the new diagnostic. Missing projects are never silently redirected.

# Native select interactions

- Goal: make selection of standard HTML select controls reliable through D1V browser tools, without changing physical mouse state or active tab.
- Background: isolated real Chrome smoke test showed click + ArrowDown/Enter claims success but leaves the select unchanged.
- Validators: @session-runtime-qa headless and visible Chrome regression through actual extension and native bridge, stale/ambiguous/disabled cases, and crate tests. @docs-adoption-qa update tool guidance.
- [ ] Complete visible Chrome regression for native select support.
  - Headless Chrome native select stayed unchanged after both D1V CDP keyboard events and Puppeteer keyboard input, even when focused. Do not claim this diagnosis applies to all visible browsers.
  - Added exact single-select choice through chrome_type by ref or unique name, with synthetic input/change events and readback. Refuses ambiguous, missing, hidden, disabled, stale and multi-select controls. Text behavior remains unchanged.
  - Headless isolated integration through scripted model, d1vd, native message bridge and actual Chrome extension passed 3 tests. Selected label/value and synthetic event flags verified. Real model multi-stage benchmarks are ongoing.

# Check candidates before browser batches

- Goal: carry the measured option, arithmetic, and exclusivity checks into the shared Chrome tool description used by chat and voice.
- Background: independent planning tests showed omissions and multiple choices for single-optimum tasks.
- Validators: @session-runtime-qa real-model benchmark using the actual descriptor, Chrome crate tests.
- [x] Added optional checks for comparisons, calculations and multiple constraints without changing required actions or existing batch forms.
  - Shared-description benchmark: 45/50 on 10 simulated webpage workflows, with three extra-tool rejections and two incorrect selections.
  - Candidate: 49/50, one omitted file. All 50 original actions and check arrays were replayed through extension runTool and isolated Chrome with an API adapter, preserving the single failure and 349 steps. This does not cover the installed extension or full application.
  - 33 matched tasks outside the initial heavy-load sample had model-wait medians 6.59s without checks and 6.78s with checks. Timings are observational and affected by machine load.
  - cargo fmt check and 24 Chrome library tests passed, including checks optionality and existing actions schema. Isolated browser integration passed 3 batch tests through scripted model, d1vd, native bridge and a real extension, including checks.

# Guide controls drawn on a webpage

- Goal: guide a screenshot-selected canvas control on a shared tab with a caption, and wait for the user.
- Background: canvas controls have no accessible DOM ref, so ref-only guiding cannot target them.
- Validators: @session-runtime-qa isolated Chrome coordinate guide, stale screenshot, cancellation and normal ref regression. @docs-adoption-qa tool description and README.
- [x] Screenshot-bound coordinate guidance, viewport and image-patch validation.
  - Isolated Chromium 1208 guide regression passed 2/2, including canvas coordinates, missing and changed screenshot rejection, user click verification, plus ref, scrolling, Escape and timeout behavior. cargo test -p d1v-chrome passed 23 unit and 11 bridge tests, and cargo fmt -p d1v-chrome -- --check passed.
  - README and tool schema describe screenshot pixel coordinates. Rebuilt the local unpacked directory and zip from extension sources.
  - Risk: screenshot-patch validation precedes display and cannot detect every subsequent page mutation. Scroll or resize cancels the coordinate guide. Browser-level automated clicks can report isTrusted.

# Exact names in Chrome batches

- Goal: resolve a unique visible control by its current name inside a batch.
- Background: current refs cannot identify controls rendered by earlier actions.
- Validators: @session-runtime-qa isolated browser, @docs-adoption-qa call example.
- [x] Added short click and fill forms to chrome_batch. Documented a mixed batch in the extension README.
  - Isolated Chrome 1208 passed all 3 checks in tests/browser/run.mjs --only batch: including dynamic enablement, missing and ambiguous names, disabled and password controls, mixed refs, and stop-on-error. The extension directory and zip match source bytes. cargo fmt -p d1v-chrome -- --check passed.

# Short Codex guide turns

- Goal: reduce model waiting for read-only spoken screen guidance without changing the selected model or ordinary planning.
- Background: real browser runs show model wait dominates action execution.
- Validators: @session-runtime-qa Codex bridge unit tests and local guide probe.
- [ ] In progress: low effort for unconfigured Luna voice guide turns only.

# Compact page state for desktop control

- Goal: avoid duplicate labels and distinguish mixed/checked/disabled controls in observed Chrome traces.
- Background: nested checkbox labels appear twice, and ARIA states may be lost.
- Validators: @session-runtime-qa isolated real browser snapshots and action traces.
- [x] Chrome headless using the extension snapshot showed one checked Blue label, one mixed/disabled ARIA checkbox, and preserved distinct total text beside the price field. Repeated Blue was removed.

# Guide a user on a shared Chrome tab

- Goal: show a caption and a live target for a page ref while the user acts.
- Background: existing page tools can inspect or click but cannot wait for a user's own click.
- Validators: @session-runtime-qa (Rust and isolated Chrome harness), @docs-adoption-qa (README example).
- [x] Expose chrome_guide on a shared tab and document the standalone call in d1v-chrome/README.md.
  - cargo fmt -p d1v-chrome -- --check passed. cargo test -p d1v-chrome passed 23 unit and 11 bridge tests, including an older extension rejecting the guide without clicking.
  - node d1v-chrome/tests/browser/run.mjs --only guide: passed both checks in a fresh Chromium 1208 profile via the local model, daemon and native messaging. Covered unshared and stale refs, batch rejection, scroll tracking, literal captions, synthetic input rejection, trusted clicks, existing and new text, Esc, timeout and cleanup.
  - Compared the unpacked directory and zip in target/d1v-chrome-guide against the extension sources, retaining the local manifest key. No publishing or installation.
  - Risk: isTrusted cannot distinguish a human from browser-level automation. Verification stays in the original document. No cross-navigation success is inferred.

# Keep ZCode desktop closed during discovery

- Goal: discover and run the bundled ZCode CLI without executing its desktop entry point.
- Background: the Electron app can ignore its Node-only environment and open during usage refresh.
- Validators: @session-runtime-qa (fake desktop and Node executables, real installed CLI).
- [x] Switch the app-backed CLI to Node and verify discovery and explicit sessions.
  - Two ZCode integration tests passed using a fixture whose desktop executable fails.
    The installed CLI reports its version under Node. Isolated usage and model discovery
    against the installed bundle did not create a desktop process.

# Send now with attachments

- Goal: deliver a promoted screenshot to the current Codex turn.
- Background: the whole-agent adapter takes the item then requeues it when extras exist.
- Validators: @session-runtime-qa and @docs-adoption-qa
- [x] Verify queue promotion with pictures and mentions, transcript, and resume.
  - The daemon test reproduced requeueing before the fix. Afterward the fake Codex
    received one turn/steer with the original image bytes, text and file mention.
    The inbox emptied and resume did not repeat it. Workspace: 1098 passed, 4 ignored.

# Side chat handoff

- Goal: let /btw forward a reviewed message to its main session.
- Background: read-only side chats lack any route back to the parent.
- Validators: @session-runtime-qa and @docs-adoption-qa
- [x] Verify parent-only delivery, approval, isolation, and MCP discovery.
  - MCP integration verified one-time confirmation and session attribution. Unit tests verified rejection, cancellation, target restrictions and queued delivery. Workspace passed.

# Per-account provider usage

- Goal: return independent Codex and Claude Code account usage to macOS settings.
- Background: the existing response reports only the active account.
- Validators: @api-backend-qa (daemon usage fixtures and socket smoke).
- [x] Read quotas by explicit account, preserve the default response and exclude unfinished accounts.
  - Evidence: 13 usage unit tests passed. A temporary daemon socket smoke verified independent
    Codex quotas, Claude sign-in status per profile, pending-account exclusion, the old response,
    and the selected account and meters after a switch.

# Paired mobile sessions and quotas
Goal: let phones fork a reachable session, inspect account limits and select an existing Codex or Claude account.
Background: paired clients currently cannot fork or switch and usage lists only the active account.
Validators: @api-backend-qa remote relay and access policy, provider fixtures, workspace tests.
- [x] Verified view/control separation, full-access sources, account snapshots and release build.
  - cargo test --workspace passed. The additional relay test verified a fork, inherited permissions and rejected an unknown account. Isolated socket smoke on 0.1.57 selected existing Codex and Claude accounts, returned active and alternate rows, and rejected unknown and pending names.

# Agent comparison benchmark

- Goal: a repeatable, free benchmark of d1vd against Claude Code, Codex, pi and OpenCode
  (startup, time to first request, fixed request size, peak memory), for optimisation
  and published comparisons.
- Background: the plan's resource baseline (`docs/architecture/d1v-mac-local-workbench-plan.md`
  §8) was never recorded; its fixed-cost target is at most 4k tokens per request.
- Validators: @session-runtime-qa (d1vd driven over the real socket), @docs-adoption-qa.
- [x] `bench/agents/`: scripted model server (Chat Completions, Responses, Anthropic
  Messages), runner with clean homes and process-tree memory, README.
  - Evidence: `python3 bench/agents/run.py --runs 5` on an M4 / 24 GB, all 60 runs OK, tool
    scenario confirmed by a tool result in the next request. Medians (text): d1vd 21 ms
    cold / 2 ms warm, 14.5 MB; Claude Code 181 ms, 123 MB; Codex 704 ms, 125 MB; pi
    762 ms, 180 MB; OpenCode 891 ms, 433 MB. Main request: d1vd ~6.5k tokens (16 tools,
    19 KB of definitions), Claude Code ~12.7k, Codex ~9.6k, OpenCode ~5.2k, pi ~1.4k.
  - Residual: d1vd's fixed request size is above the 4k target. WorkBuddy's CodeBuddy
    launcher needs its own login and cannot use the scripted model, so it is not compared.
- [x] Fixed request size toward the 4k-token target (main agent, first request, bytes
  measured with `bench/agents` and the dump script).
  - Done: tool descriptions and a per-model edit tool (07396ef) 26.5 KB; shorter
    parameter descriptions and system prompt 21.6 KB -> 19.7 KB; the session and task
    tools (`sessions_list`, `session_send`, `session_read`, `task_output`, `task_stop`)
    deferred behind `more_tools` (`d1v-agent/src/deferred.rs`) 17.2 KB (11 tools, 11.4 KB
    of definitions, 5.4 KB of system prompt). A deferred tool is offered from the request
    after `more_tools` named it or the model called it; it stays registered, so a call
    that skips the lookup still runs. After a compaction the lookup is forgotten and the
    tool is hidden again until asked for.
  - Evidence: `cargo test --workspace` green; new tests
    `a_deferred_tool_is_offered_after_more_tools_looked_it_up`,
    `deferred_tools_are_offered_once_looked_up_or_called`,
    `more_tools_returns_the_definitions_it_holds`, prompt test extended.
  - Residual: not yet tried with real models (do they call `more_tools` first, or call
    a hidden tool directly); about 1.2 KB above 16 KB (4k tokens at 4 bytes per token).
- [x] Resource baseline, robustness and desktop comparison harnesses, CodeBuddy added;
  full run on the installed notarized d1vd 0.1.55 recorded in `bench/RESULTS.md`.
  - Evidence: `bench/agents/{run,resource_bench,robust}.py`, `bench/desktop/run.py`;
    idle 4.0 MB / 0.00% CPU, 20 tasks +5.9 MB, 50k-event resume 174 ms and 155 MB, only pi
    leaves an orphan process, D1V 26 MB install and 1.8 s cold launch.
  - Residual: `events.subscribe` without `tail` is refused above about 4,000 events
    (hub queue 4,096); check the app always passes `tail`. Not measured: Terminal-Bench,
    session-switch latency and streaming smoothness in the apps, energy, cold launch of
    Claude and ChatGPT.

# WorkBuddy CodeBuddy CLI

- Goal: expose the existing CodeBuddy installation in the native D1V session picker.
- Background: WorkBuddy ships only its lite bundle. The raw launcher reports a version
  but cannot start its full bundle. Its lite launcher handles JSON print mode; the local
  ACP probe exits without a handshake. Standalone npm installations use normal CLI discovery.
- Validators: @session-runtime-qa and @cli-json-qa with a fake child and a real logged-out CLI
  smoke check. The vendor handles its own login in WorkBuddy or through CodeBuddy's `/login`.
- [x] Discover and route CodeBuddy with D1V-owned tools. The actual daemon lists
  `agent:codebuddy` and its default model with a Finder-style PATH. Daemon unit tests
  (60 passed, 1 ignored) and the fake-CLI routing test passed. The WorkBuddy 2.185.0
  light bundle accepted the print flags and reported missing authentication under an
  isolated home. Live authenticated generation remains unverified.
- [x] Notarize and install the updated macOS app. Confirm CodeBuddy · WorkBuddy · Default
  appears in the installed application's model menu. The macOS suite recorded 732 cases,
  25 skipped and no failures, and the iOS build passed. Windows uses normal executable
  and npm shim discovery, with live Windows verification still open.

# Native desktop agent routing and usage

The existing session options select one provider and model. Local CLIs use their
own login state. See [the RPC examples](docs/local-daemon/ARCHITECTURE.md#local-desktop-agents).

- Previous batch verified model routing and usage over the daemon socket and shipped the
  notarized macOS build. The four prior agents and their usage results were checked locally.
- [ ] @auth-state-qa live alternate CLI login and expired token verification,
  paid generations, and Windows native validation remain open. Windows packaging
  requires MakePri.exe and cross-checking aws-lc-sys requires Windows C headers.
  Check the packaged app on Windows with each CLI signed in and signed out.
  OpenCode Console fallback is not implemented.

# Goal: Windows security review fixes for the local daemon

## Current Execution

- Goal: fix the security review findings H1, M4–M8, L1–L4 in the Windows port of
  `d1vd` without changing macOS or Linux behaviour.
- Background: contract in `docs/local-daemon/ARCHITECTURE.md` ("Windows", including
  "Threat notes" and "No sandbox, so no grants"). Every behaviour change is
  `cfg(windows)`; `PROTOCOL_VERSION` stays 1 and the one wire change
  (`Approval.unsandboxed`) is additive and sent only when true.
- Selected validators: `@session-runtime-qa`, `@cli-json-qa`.
- Todo:
  - [x] H1 command checker: Windows program spellings (separators, case, `PATHEXT`,
    trailing dots), nested `cmd /c`, `powershell -Command`, `iex`, `start`, `wsl`,
    PowerShell/cmd tokenizer (`win_shell.rs`) with delete and write target checks,
    delete/wipe words and unreadable commands ask under full access, Windows
    `NO_GRANT`.
    - Evidence: `permissions::windows_tests::recursive_delete_of_home_is_refused_in_every_spelling_and_preset`
      (44 spellings x 4 presets, all deny),
      `powershell_and_cmd_ask_under_full_access_for_deletes_and_unreadable_commands`,
      `powershell_and_cmd_writes_into_protected_locations_are_refused`,
      `windows_program_spellings_are_recognised`; `win_shell::tests` (4, run on every
      platform).
  - [x] M4 network paths: classified from text before any file access (`fsx::resolve`
    returns them unopened); reads ask, writes and deletes refused, loopback admin
    shares and device paths refused; tools refuse before their first access;
    attachments and mentions too.
    - Evidence: `network_paths_are_decided_without_touching_them` (a probe in
      `fsx::resolve` and `read_verdict` records every path opened: none is a share);
      `fsx::windows::tests` (3, every platform).
  - [x] M5 Win32 names: non-existing components compared as Win32 creates them;
    streams refused for writes; 8.3-looking names ask.
    - Evidence: `trailing_dots_spaces_and_streams_do_not_bypass_protected_folders`.
  - [x] M6 no sandbox, so no shell grants on Windows (`shell_grants_disabled`), and
    `Approval.unsandboxed`; `%LOCALAPPDATA%\D1V` and `%LOCALAPPDATA%\ai.d1v`
    write-protected.
    - Evidence: `shell_commands_get_no_grants_on_windows`,
      `event::tests::unsandboxed_is_sent_only_when_true`,
      `tool_tests::shell_approvals_per_preset` (Windows branch: no pattern,
      `unsandboxed`; the one existing Windows test changed).
  - [x] M7 `.git` writes ask under every preset with no grant; the daemon's git runs
    with `core.fsmonitor=false`, `core.hooksPath=NUL`, `GIT_CONFIG_NOSYSTEM=1`.
    - Evidence: `git_folder_writes_always_ask`,
      `worktree::tests::the_repository_cannot_make_the_daemons_git_run_programs`
      (the hook runs for plain git, not for the daemon's `status` / `worktree add`).
  - [x] M8 elevation: `d1vd` refuses to run elevated without `--allow-elevated`;
    elevated objects get `S:(ML;;NWNR;;;HI)`; the server admits clients at its own
    integrity or above (never below medium); `Peer::Unknown` refused.
    - Evidence: VM as SYSTEM: `d1vd` exits 2 with the reason, `--allow-elevated`
      starts and `--stop` stops it; `ipc::windows::tests::a_client_below_the_daemons_integrity_cannot_open_the_pipe`
      (as SYSTEM a medium-integrity impersonated client is refused, proving the label;
      as the user a low one is refused), `integrity_rules`.
  - [x] L1 stop event reused only when this user owns it; ARCHITECTURE corrected
    (squatting is a denial of service, not prevented).
    - Evidence: `a_stop_event_owned_by_another_account_is_refused` (runs elevated / as
      SYSTEM; skipped as an ordinary user).
  - [x] L2 client refuses endpoints other than `\\.\pipe\…` and servers below
    medium integrity.
    - Evidence: `only_local_pipes_are_endpoints`,
      `a_remote_endpoint_is_refused_without_opening_it`, `integrity_rules`.
  - [x] L3 Startup folder, PowerShell profiles (also the Documents known folder),
    Git Bash start-up files and `.gitconfig`, Windows Terminal settings
    write-protected; PSReadLine history secret.
    - Evidence: `windows_start_up_and_app_folders_are_protected`.
  - [x] L4 `NoDefaultCurrentDirectoryInExePath=1` for every task.
    - Evidence: `tests::windows_cmd_tasks_do_not_run_programs_from_the_working_directory`.
  - [x] macOS and Linux unchanged.
    - Evidence: `cargo test --workspace` on macOS 854 passed, 0 failed, 1 ignored
      (846 + 8 platform-independent tests: `win_shell` 4, `fsx::windows` 3, the
      `unsandboxed` wire test); `cargo tree --workspace --target aarch64-apple-darwin
      -e all` identical to HEAD; the app's `LocalDaemonIntegrationTests` passed (6)
      against this `d1vd`.
  - [x] Windows suite.
    - Evidence: VM (Windows 11 ARM64), `cargo test --workspace` as the logged-in user:
      857 passed, 0 failed, 1 ignored (baseline 833 + 24 new); `cargo fmt --check`
      clean.
  - [x] H1 follow-up: PowerShell/cmd deletes refused whatever shell runs them.
    - Cause: in Git Bash `Remove-Item` was an unknown program (no rule), so the Ask
      preset only asked; only the system dialect's rules ran.
    - Fix: PowerShell/cmd command names met in another shell get those rules
      (`foreign_verb`), and `shell_verdict` merges the refusals of all three readings.
    - Evidence: `powershell_and_cmd_deletes_of_home_are_refused_in_every_shell`
      (43 spellings × 3 shells × 4 presets) fails against d40461a's `permissions.rs`
      (`None ReadOnly Remove-Item ~ -Recurse: Ask`) and passes now;
      `ordinary_commands_are_not_refused_by_the_other_shells_rules` passes. VM: 859
      passed, 0 failed, 1 ignored; fmt clean. macOS: 854 passed, 0 failed, 1 ignored.
  - [x] `d1vd --version` (prints `d1vd <version>`, exit 0, no local home or lock) and a
    Windows version resource in `d1vd.exe` (`d1v-daemon/build.rs`, `winresource` 0.1.34,
    MIT, build-dependency only on a Windows host). Other arguments unchanged (the macOS
    app starts `d1vd` with none).
    - Evidence: `tests/version.rs` (stdout exact, home not created); macOS 855 passed,
      0 failed, 1 ignored; `cargo tree --target aarch64-apple-darwin -e normal,build`
      identical to HEAD. VM: release builds for aarch64 and x86_64 (SDK 22621 arm64
      `rc.exe`), `d1vd.exe --version` -> `d1vd 0.1.55` for both (machine 0xAA64 /
      0x8664), `VersionInfo`: FileVersion/ProductVersion 0.1.55 (raw 0.1.55.0),
      ProductName D1V, FileDescription "D1V local daemon", InternalName d1vd,
      OriginalFilename d1vd.exe; `version` and `signals` tests pass on ARM64.

### Validator Handoff

- Result: passed on macOS and on the Windows VM.
- Checked: every spelling in the review, network-path I/O (probe), Win32 name
  folding, grants and the approval flag, `.git`, git hardening, elevation refusal and
  labels as SYSTEM, stop-event ownership, endpoint checks, cmd search path.
- Failed: none.
- Not checked: an elevated client of the same user against an unelevated daemon (no
  elevated same-user session on the VM; by design it is refused as `Peer::Unknown`);
  the Windows app's handling of `unsandboxed`.
- Risk: PowerShell and cmd commands with delete words or constructs the tokenizer
  cannot read now ask under full access, and every shell command on Windows asks
  outside full access (more prompts). Repository filters during the daemon's
  `git status` and `git config core.fsmonitor` through the shell remain (ARCHITECTURE
  "Threat notes").
- Plan update: complete.

---

## Completed handshake work

The additive `hello.methods` field and dispatch checks are documented in `docs/local-daemon/ARCHITECTURE.md`.

# Goal: Local daemon (`d1vd`) on Windows

## Current Execution

- Goal: build and run `d1vd`, the `d1v daemon` client commands and the Chrome
  bridge on Windows 10/11 (ARM64 and x64) for a native Windows app, without
  changing how the daemon behaves or builds on macOS.
- Background: contract in `docs/local-daemon/ARCHITECTURE.md` ("Windows").
  Platform code sits behind `d1v_core::ipc`, `d1v_core::secure`,
  `d1v_core::shell`, `d1v-daemon/src/sys.rs` and `d1v-tasks/src/sys/`.
- Selected validators: `@session-runtime-qa`, `@cli-ux-qa`.
- Todo:
  - [x] Transport: per-user named pipe `\\.\pipe\d1vd-<sha256(root)[..32]>`,
    owner-only DACL, first-instance flag, remote clients refused, server and
    client check each other's user SID; `d1vd --print-endpoint`.
    - Evidence: `ipc::tests` (3 clients x 20 lines concurrently, nothing
      listening, a second listener on the same pipe fails with AddrInUse),
      `paths::tests::windows_key_text_follows_the_documented_rule` (fixed
      test vector), `bridge_e2e` and every daemon e2e test over the pipe.
  - [x] Stop without signals: Ctrl+C/Break/Close/Logoff/Shutdown and the stop
    event `Local\d1vd-stop-<key>`; `d1vd --stop`.
    - Evidence: `signals::d1vd_stops_when_asked_while_running_without_a_console`
      (detached, no console; a second daemon fails with "already running";
      `--stop` ends it with exit 0 and removes the pipe).
  - [x] Tasks in kill-on-close Job Objects, Ctrl+Break then TerminateJobObject,
    sampling from job accounting, working set and the TCP table.
    - Evidence: `cargo test -p d1v-tasks` on Windows (34 passed), including
      `stop_kills_the_whole_process_group`, `stop_escalates_to_sigkill`,
      `sampler_reports_memory`, `sampler_reports_listening_ports` and
      `windows_tasks_die_with_their_job`.
  - [x] Shell: Git Bash, then pwsh, Windows PowerShell, cmd; named to the model
    on Windows only; PowerShell/cmd commands always count as unchecked.
    - Evidence: `shell::tests` detection order (never the WSL launcher).
  - [x] Files: owner-only DACL for secrets, `ReplaceFileW` keeps the ACL,
    `\\?\` dropped after canonicalize, reserved names refused, drive roots,
    system folders and AppData protected, Git Bash paths understood.
    - Evidence: `fsx::tests::atomic_write_keeps_the_acl_on_windows`,
      `permissions::windows_tests` (6), `ipc::windows::tests::a_private_file_is_recognised_and_a_plain_one_is_not`.
  - [x] Chrome bridge: HKCU NativeMessagingHosts keys (Chrome, Chromium, Edge,
    Brave), `chrome-bridge.cmd` launcher, bridge over the pipe.
    - Evidence: `manifest::tests` on Windows (tests register under
      `HKCU\Software\ai.d1v\test-hosts`, never a browser's key), `bridge_e2e` (7).
  - [x] CI: a `windows-latest` job next to the Linux one.
  - [x] macOS unchanged.
    - Evidence: `cargo test --workspace` 842 passed, 0 failed, 1 ignored: the
      HEAD baseline (835 + 1 ignored) plus 7 new cross-platform tests, names
      diffed with `-- --list`; `cargo tree --target aarch64-apple-darwin` equal
      to HEAD; Cargo.lock only gains edges to crates already locked; the app's
      `LocalDaemonIntegrationTests` passed (6) against this `d1vd`.

### Validator Handoff

- Result: passed on Windows 11 ARM64 (VM) and macOS.
- Checked: `cargo test --workspace` on Windows 11 ARM64 as the signed-in user
  with Git Bash installed: 828 passed, 0 failed, 1 ignored (the same ignored
  test as on macOS). Gated on Windows: the reclaim-after-restart tests and
  the legacy `ps` token test (tasks cannot outlive the daemon there), the
  `/proc` and `ps` sampler tests, the Unix-path permission rules
  (`permissions/tests.rs`; Windows rules in `permissions/windows_tests.rs`),
  the Seatbelt profile test and the sampler bench.
- Failed: none.
- Not checked: Windows x64 tests (CI job added, not run here), a real Chrome
  install talking to the bridge, logoff/shutdown events (handled, not
  exercised).
- Risk: tasks never survive the daemon on Windows (no reclaim after restart);
  the permission engine reads `/c/...` Git Bash paths but not MSYS mounts such
  as `/tmp`; there is no command sandbox on Windows.
- Plan update: complete.

---

# Goal: `d1v cron check` and id-or-name cron addressing (v0.1.55)

## Current Execution

- Goal: follow the d1v Jobs Worker contract change: error bodies carry an
  optional `hint`, cron routes accept an id or a name, and
  `POST /v1/crons/check` probes each cron's target without credentials.
- Background: a cron whose route is missing or answers unsigned callers only
  shows up later as failed or forged deliveries. `d1v cron check` and the
  check after `d1v cron sync` report it at once. `sync_after_deploy` is left
  alone: the new deployment may not be live when it runs.
- Selected validators: `@cli-ux-qa`, `@cli-json-qa`, `@api-backend-qa`,
  `@docs-adoption-qa`.
- Todo:
  - [x] `JobsError::Api` keeps the Worker's `hint` and prefers it over the
    built-in per-code text.
    - Evidence: `worker_hint_wins_over_the_built_in_text` (a blank hint falls
      back to the per-code text); `d1v cron rm nope` against a local mock
      printed the Worker's hint in text and in the JSON error.
  - [x] `d1v cron update|rm|run <ID|NAME>` help and messages.
    - Evidence: `cron rm --help` shows `<ID|NAME>`; `run_and_rm_hit_cron_routes`
      sends a name as one percent-encoded path segment.
  - [x] `d1v cron check [ID|NAME]`: one line per check, raw `data` in JSON,
    exit 1 when a check fails.
    - Evidence: `check_passes_when_every_route_refuses_unsigned_callers`,
      `check_fails_the_command_when_a_route_fails`. Built binary against a
      local mock: exit 1 with a failing check, stdout one JSON document
      (`{ ok, checks }`), stderr empty; exit 0 when all pass. The failure is
      `Error::CheckFailed`, which sets the exit code and prints nothing more.
  - [x] `d1v cron sync` checks the routes afterwards (`--no-check` skips);
    a failing check or an older Worker (404) never fails the sync.
    - Evidence: `sync_reports_failing_route_checks_without_failing`,
      `sync_survives_a_worker_without_the_check_route` (404 and nothing
      listening). Built binary: exit 0, warning lines in text, `"checks"` in
      JSON, no `"checks"` key with `--no-check` or a 404.
  - [x] README, README.zh-Hans and `skills/d1v/SKILL.md`.
    - Evidence: both READMEs gained a crons section and a Core Resources row;
      the skill documents `cron check`, the problems, exit code and `"checks"`.
  - [x] Workspace version 0.1.55.
    - Evidence: `cargo fmt --all -- --check`; `cargo test` (214 CLI + 2 binary
      tests passed); `cron --help`, `cron check --help`.

### Validator Handoff

- Result: passed for the CLI; the Worker side is not released yet.
- Checked: help text and value names, text and JSON output of `cron check` and
  `cron sync`, exit codes, stdout/stderr separation, hint passthrough.
- Passed: all checks above, against httpmock and a local mock server.
- Failed: none.
- Not checked: the live Worker at jobs.d1v.ai (the check route and
  name addressing ship there separately).
- Risk: `d1v cron check` against an older Worker fails with 404 `NOT_FOUND`
  and the generic id-or-name hint. `cron rm <name>` falls back to
  `{ "id": <what was typed>, "deleted": true }` when the Worker returns no data.
- Plan update: complete.

---

# Goal: Local daemon (`d1vd`) for the native macOS workbench

## Current Execution

- Goal: run coding-agent sessions on the user's Mac behind a Unix-socket protocol,
  with one task model so every background task is visible, tagged with its origin.
- Background: product plan in `d1v_sever/docs/architecture/d1v-mac-local-workbench-plan.md`;
  engineering contract in `docs/local-daemon/ARCHITECTURE.md`.
- Selected validators: `@session-runtime-qa`, `@cli-ux-qa`, `@cli-json-qa`.
- Todo:
  - [x] Protocol (`d1v-proto`) and interfaces (`d1v-core`).
    - Evidence: `cargo build --workspace` passes.
  - [x] `d1v-store`: SQLite implementation of `Store`.
    - Evidence: `cargo test -p d1v-store` (20 passed), including the query-plan
      test that rejects full scans and the version-1 upgrade test. One writer
      plus a read-only pool; `benches/store.rs` measured 8 readers at 5,352
      event pages/s (720 before the split) and writer p99 1.12 ms under mixed
      load (11.9 ms before).
  - [x] `d1v-tasks`: process-group supervisor, wake notes, reclaim after restart.
    - Evidence: `cargo test -p d1v-tasks` (41 passed). Resource sampling reads
      `libproc` directly: 12 µs per process group against 62.9 ms for the
      former `ps` + `lsof` (`benches/sampler.rs`).
  - [x] `d1v-tools`: read/write/edit/patch/glob/grep/shell/todo, permissions, sandbox.
    - Evidence: `cargo test -p d1v-tools` (73 passed).
  - [x] `d1v-agent`: OpenAI-compatible client, turn loop, compaction, subagents.
    - Evidence: `cargo test -p d1v-agent` (46 passed).
  - [x] `d1v-daemon`: socket server, hub, approvals, session runner, `d1v daemon`.
    - Evidence: `cargo test -p d1v-daemon` (2 unit + 5 end-to-end over the real
      socket with a scripted model: approval before a command, rejection,
      fail-closed with no client listening, a background task waking its
      session, refusal before `hello`). `d1v daemon run|status|tasks` checked by
      hand against a running daemon, text and `--format json`.
  - [x] The Mac app's client drives a real `d1vd`.
    - Evidence: `LocalDaemonIntegrationTests` in `d1vai_app/apple` passes with
      `TEST_RUNNER_D1VD_BIN` set (create, send, approve, tool result, task
      tagged with its session, tail, rename, archive).
  - [x] Model protocols: Chat Completions, Responses and Anthropic Messages on one
    SSE transport, chosen per profile; reasoning effort; pictures and PDFs to
    models that accept them.
    - Evidence: `cargo test -p d1v-agent` and `d1v-daemon/tests/protocols.rs`
      against scripted local servers. No request has been sent to a real
      provider yet.
  - [x] Agent loop checked line by line against `docs/local-daemon/agent-loop-spec.md`
    (19 `PORT:` items) and the gaps closed: background-only subagents with
    follow-ups by id, rejection with feedback, supervised shell overflow,
    one-at-a-time approvals, cooperative stop, `tool_started` markers,
    persisted reasoning replay, schema-driven argument repair, the generic
    output cap, retry budgets. Delegation guidance follows Claude Code's.
    - Evidence: `cargo test --workspace` (700 passed), including
      `a_subagent_runs_as_a_background_task_and_reports_to_its_parent` over the
      real socket, store and supervisor.
  - [x] Session options: `models.list`, effort, per-session git worktrees,
    `env.status` / `env.merge`, options applied mid-turn.
    - Evidence: `d1v-daemon/tests/sessions_options.rs`; the Mac app's
      `LocalDaemonSessionOptionsTests` against a real `d1vd`.
  - [x] Account default project: `account.set_default_env` /
    `account.clear_default_env` / `account.status`; its PAI key (`account.json`,
    0600) is the last fallback before "no model is configured", for turns and
    titles; `models.list` marks PAI `account_default`.
    - Evidence: unit tests in `d1v-daemon/src/models.rs` (order, list, file mode,
      no key in status) and
      `the_account_default_project_runs_folders_without_a_key` in
      `d1v-daemon/tests/e2e.rs` over the real socket.
  - [x] Provider profiles from the app: `providers.save` / `providers.remove` /
    `providers.test`; keys stay in the 0600 `providers.json` (Keychain still
    planned), a stored key is never sent to a new host.
    - Evidence: unit tests in `d1v-daemon/src/models.rs` (file mode, key kept or
      refused on edit, broken file kept, redacted Debug, test against a fake endpoint).
  - [x] Session titles with a gitmoji, generated by a registered titler or the
    session's model.
    - Evidence: the title scenarios in `d1v-daemon/tests/e2e.rs`.
  - [x] Chrome bridge (`d1v-chrome`): MV3 extension with a side panel, native
    messaging host, 18 `chrome_*` tools, per-site permission.
    - Evidence: `node d1v-chrome/tests/browser/run.mjs` (27 scenarios in a real
      Chrome for Testing). Not yet tried in a branded Chrome with a user's own
      profile, nor in Edge, Brave or Arc; the site-permission prompt and the
      toolbar click need a person.
  - [x] Chrome working group: tabs the agent works in sit in an orange
    "⌛ <session title>" group, "✋" while the session waits for the user, dissolved
    when the turn ends (tabs moved back, still shared); the user's own groups and
    renamed groups are left alone. Scope moved from the "D1V" group to a shared-tab
    list.
    - Evidence: `node d1v-chrome/tests/browser/run.mjs` (30 scenarios, three new) and
      `session_states_reach_the_extension_while_the_session_uses_the_browser` in
      `d1v-chrome/tests/bridge_e2e.rs`.
  - [x] Computer use (macOS app, Direct build): the app registers provider
    `computer` on its own connection ("app-computer") with `computer_list_apps`,
    `computer_snapshot`, `computer_screenshot` (read-only) and
    `computer_request_access`, `computer_act` (approval). Background control:
    Accessibility actions first, window-addressed events otherwise, one-window
    ScreenCaptureKit pictures through `ProviderResult.image`; access per app and
    session; terminals, password managers, security prompts and D1V itself are
    blocked, browsers read-only. The transcript card keeps the first step's
    picture; the window gets an orange outline and a Stop pill (✋ while waiting).
    No daemon change.
    - Evidence: `D1VTests/ComputerUseTests.swift` and
      `testComputerUseToolsGoThroughTheAppAndNeedAccessPerApp` in
      `D1VTests/LocalDaemonIntegrationTests.swift` (real d1vd, scripted model);
      the driver tried by hand against TextEdit (menu, typing incl. Chinese, ⌘A,
      ref and coordinate clicks, scrolling) with the frontmost app and cursor
      unchanged. Apps that only act on the first responder (⌘-shortcuts with no
      menu item) still need the window in front.
  - [x] Session bus: `sessions_list` and `session_send {to, message?,
    notify_when_idle?}` for main agents (not subagents), `<session-message from=…>`
    envelopes that never authorize, one-shot `<session-idle>` notices on turn end or
    archive, and a ping-pong bound (10 sends a minute; 4 sends from turns no person
    started until the user writes again). See "Session bus" in
    `docs/local-daemon/ARCHITECTURE.md`.
    - Evidence: `cargo test --workspace` (726 passed, 0 failed). New: 14 unit tests in
      `d1v-agent/src/bus.rs` (list filtering, delivered vs queued, refusals, one-shot
      notify, archive, rate window, ping-pong budget);
      `a_session_message_runs_a_turn_in_its_envelope_and_tells_watchers_when_idle` and
      `subagents_do_not_get_the_session_bus` in `d1v-agent/src/tests.rs`; the wire
      test `a_session_source_carries_the_senders_title`; five end-to-end tests in
      `d1v-daemon/tests/e2e.rs` over the real socket with a content-routed fake model:
      `a_session_messages_an_idle_session_and_hears_back_with_an_idle_notice`,
      `a_message_to_a_busy_session_waits_for_its_turn_to_end`,
      `session_send_refuses_unknown_and_self_targets`,
      `archiving_a_watched_session_sends_a_deleted_notice`,
      `two_sessions_replying_to_each_other_stop_after_the_unattended_budget`; the
      e2e suite ran 10 times in a row without a failure.
    - App evidence (d1vai_app `ded073f`): `xcodebuild test` with
      `D1V_DISTRIBUTION_FLAGS=DIRECT_DISTRIBUTION` and the Direct entitlements (the
      sandboxed test host cannot write `/tmp`) ran 440 tests, 18 skipped, 0 failed,
      including the real-daemon `testOneSessionsMessageReachesAnother`. In the running
      app, against a fresh `d1vd` and a scripted model, Lead's `session_send` row reads
      "Sent to Helper", Helper's reply shows as a "From Helper" row that opens Helper,
      and the idle notice shows as "Helper is idle".
  - [x] Composer features, daemon side (contract: `docs/local-daemon/composer-protocol.md`):
    attachments and mentions on `sessions.send` (pictures/PDFs copied under
    `<home>/attachments/<session>/` and sent as native parts in Chat, Anthropic and
    Responses), `files.search` (per-folder cached path index, background refresh),
    `commands.list` / `commands.expand`, `sessions.fork`, `sessions.side`,
    `sessions.create` `report_to`, `sessions.compact`, agent tool `session_read`.
    Store migration 5 (inbox `extras`, session links); old inbox rows still read.
    - Evidence: `cargo test --workspace` (761 passed, 0 failed, 1 ignored; 726 before).
      New: proto `attachments_and_mentions_on_the_wire`; core `base64_matches_rfc_4648`;
      store `inbox_extras_round_trip_and_old_rows_still_read`,
      `composer_session_links_and_batched_events`; agent `user_attachments_are_native_*`
      (openai, anthropic, responses), `composer_blocks_and_media_follow_their_message_after_a_summary`,
      4 `fork::tests`, `side_sessions_are_not_listed`, 3 `session_read_*`,
      `a_report_to_subscription_is_one_shot`, `a_user_attachment_reaches_the_model_as_a_native_part`,
      `a_side_session_gets_no_subagent_or_session_bus_tools`,
      `compact_now_summarises_and_refuses_when_there_is_nothing`; daemon 2 `attachments`,
      4 `files` (incl. 50,500-entry tree: warm query 28 ms debug / 1.2 ms release, cold
      walk 70 ms release), 2 `commands`, `side_titles_are_one_line_and_short`; six
      end-to-end tests in `d1v-daemon/tests/e2e.rs` over the real socket:
      `a_picture_attachment_reaches_the_model_and_the_event`,
      `bad_sends_and_unknown_sessions_are_refused`,
      `a_side_question_answers_without_touching_or_waking_the_parent`,
      `a_fork_continues_with_the_source_history`,
      `a_fork_from_an_earlier_turn_leaves_out_what_came_after` (`sessions.fork` takes an
      optional `through_seq`: "Fork from here"),
      `a_linked_subtask_is_told_to_report_and_its_parent_hears_when_it_ends`,
      `files_search_commands_and_compact_round_trip`. The e2e suite (23 tests) ran 13
      times in a row without a failure.
    - Bypass Permissions (`FullAccess`) no longer asks about commands that are only
      unreadable to the analyser or reach outside the working directory (`2650e8e`,
      `protected_shell_commands_under_full_access`,
      `writes_outside_cwd_ask_unless_full_access_and_protected_are_denied`; workspace 822
      passed). Deletes outside the folder, disk tools and protected locations are unchanged.
      App side (d1vai_app `8e752e0`): the first switch to it offers Accessibility and Full
      Disk Access once.
    - Side sessions stay read-only: `sessions.update` refuses another preset for them
      (`1ac8fa3`, asserted in `a_side_question_answers_without_touching_or_waking_the_parent`).
    - App side (d1vai_app `a4aad67`, `a8126f8`): native NSTextView composer (IME-safe
      Return, prompt history, per-session drafts), `/` menu (16 built-ins plus custom
      commands), `@` menu (sessions, then `files.search`), attachments (+ menu, paste,
      drag and drop, off-main ImageIO downscale, Quick Look), Side Chat pane for `/btw`.
      Evidence: `xcodebuild test` with the Direct flags ran 482 tests, 18 skipped,
      0 failed, including 25 new unit tests in `D1VTests/ComposerTests.swift` and the
      real-daemon `LocalDaemonComposerTests.testComposerCallsAgainstARealDaemon`. Seen in
      the running app against a fresh `d1vd`: a message sent with a picture, a file and
      two mentions renders its thumbnail and chips; the side session stays out of the
      sidebar and the Side Chat tab appears; typing `/` opens the menu. A rendered
      snapshot confirmed the menu sits above the field after `a8126f8`.
    - Driven through the real views (d1vai_app `88003b1`..`bf90bcf`): real key events
      (Return, Tab, Esc, Shift+Tab, arrows, Backspace) into the NSTextView for the `/` and
      `@` menus, mention chips, the attachment strip and its limits, drop targets, Side
      Chat (ask, follow-up, two tabs, close), drafts, history and `/subtask`; 33 snapshots
      looked at. The New Session page has the same composer (`2394f23`): `@` over the
      chosen folder, custom commands, `/model` `/effort` `/mode`, attachments, all sent in
      the first `sessions.send`. Claude-style cards (`a893776`): long pastes (over 1,000
      characters or 20 lines) become an editable "PASTED" card, image and file cards, a
      round delete button, an accepted `/command` shown as one blue token, accent-filled
      menu selection. Stale `session.changed` echoes no longer undo a newer local model or
      effort change (`bf90bcf`). Evidence: two full `xcodebuild test` runs on `bf90bcf`,
      513 tests, 19 skipped, 0 failed each. By hand in the running app: `/` filtering,
      `/btw` with a follow-up in the Side Chat pane, `@` file mention sent with its
      resolved path, `/mode`, a custom `/review src/`, `/fork`; on `bf90bcf`: `/bt` keeps
      `/btw` selected under a still pointer, the accepted `/btw` shows as a blue token, a
      PNG dragged from Finder becomes an image card (drop highlight shown), hovering shows
      the delete button and clicking it removes the card, a 40-line ⌘V paste becomes a
      PASTED card and is sent (real Return) as "Pasted Text.txt", and the New Session page
      sends its first message with an `@parser.rs` mention after creating an environment.
    - Not yet: no real provider has received a user picture; attachment folders are not removed when a session is archived; changing a
      field A → B → A quickly can still show B briefly.
  - [x] Offline use with local and LAN models (no wire change; `PROTOCOL_VERSION` 1):
    a profile without pinned models runs on the first model its endpoint lists
    (`GET {base}/models`, as `models.list` shows it) instead of failing with "lists no
    model"; requests to localhost, private, link-local and `*.local` addresses skip the
    system proxy (`d1v_agent::is_local_address`); PAI (folder key or account default)
    that cannot be reached at all (DNS, no route, refused) fails the turn at once with
    `LlmError::Unreachable` and a message pointing at Settings > Model Providers, instead
    of the hour of unreachable retries. Keyless profiles already worked (no
    `Authorization` header when the key is empty).
    - Evidence: `cargo test --workspace` (773 passed, 0 failed, 1 ignored). New:
      `d1v-daemon/tests/local_models.rs`
      `an_offline_account_default_fails_fast_then_a_keyless_local_model_runs_the_session`
      over the real socket against a keyless fake OpenAI-compatible server on 127.0.0.1
      that refuses any request carrying a key (account default on a closed port fails in
      under 10 s with the hint; `providers.test` and `models.list` discover its models;
      `providers.save` without a key and `make_default`; a session naming no model and one
      naming the second model both complete; no key in `providers.json`);
      `an_offline_cloud_endpoint_fails_at_once_and_points_at_local_models` and
      `other_cloud_errors_pass_through` in `d1v-daemon/src/models.rs`;
      `local_and_lan_addresses` and `internet_addresses` in `d1v-agent/src/address.rs`.
    - App side (d1vai_app, uncommitted): connectivity monitor, offline gating of cloud
      screens, offline launch, local-only workbench without an account, Local and LAN
      Models presets in Settings > Model Providers. `xcodebuild test` (Direct flags) ran
      582 tests, 19 skipped, 0 failed apart from the known-flaky
      `testTaskChangedPipelineRealTime`, which passed on rerun.
    - Not yet: tried against a real Ollama / LM Studio / vLLM server; Anthropic-protocol
      LAN servers are untested offline (code path unchanged).
  - [x] Pending messages (wire additive, `PROTOCOL_VERSION` 1; contract in
    `docs/local-daemon/composer-protocol.md` section 9): `inbox.list`, `inbox.cancel`
    (returns the item; `not_found` once a turn took it), `inbox.promote` ("Send now":
    `queue` → `steer` in place, wakes an idle session), notification `inbox.changed
    {session_id, items}` to the session's subscribers after every push, take, cancel and
    promote (`EventSink::inbox_changed`, read and queued under one hub lock so the last one
    is current; sent after the `message` events of a take); `sessions.send` answers
    `{inbox_id}`. No schema change.
    - Evidence: `cargo test --workspace` (778 passed, 0 failed, 1 ignored). New: proto
      `pending_items_on_the_wire`; store `pending_inbox_lists_cancels_and_promotes` and the
      three new statements in `queries_use_indexes`; two end-to-end tests in
      `d1v-daemon/tests/e2e.rs` over the real socket:
      `pending_messages_can_be_listed_cancelled_and_promoted_during_a_turn` (a turn held on
      an approval; three queued items listed in order and announced; the cancelled one
      never reaches the model or the log; the promoted one lands between the tool result
      and the first `turn_finished`; the last queued one starts the second turn; unknown
      ids and sessions are `not_found`; the last `inbox.changed` is empty) and
      `an_unwatched_session_gets_no_inbox_notices_and_lists_an_empty_inbox_when_idle`. The
      e2e suite (26 tests) ran 5 times in a row without a failure.
    - App side (d1vai_app, uncommitted): pending rows under the transcript (dimmed dashed
      bubble, "Queued" / "Sending…"), always-visible Send now, Cancel and edit (text back
      into the composer before any started draft), Copy; silent on a daemon without
      `inbox.list`. `xcodebuild test` (Direct flags, real `d1vd`) ran 602 tests, 19
      skipped, 0 failed, including `testQueuedMessagesCanBeCancelledAndSentNow` against a
      real daemon, 5 new store tests in `LocalAgentStoreTests` and
      `testInboxShapesRoundTrip`; the iOS Simulator build succeeds. Not yet looked at in
      the running app.
  - [x] Rewind (wire additive, `PROTOCOL_VERSION` 1; contract in
    `docs/local-daemon/composer-protocol.md` section 10): `sessions.rewind {session_id,
    through_seq}` appends `rewound {through_seq}` (the result and a notification like any
    event); every event after `through_seq` and before the rewind leaves what is derived
    from the log (`rewind::visible`, one forward pass: history, fork seed, `session_read`,
    subagent follow-ups, interrupted-turn repair, titles). Nested and overlapping rewinds
    compose (union). Turns, calls and approvals the cut leaves open get closing events.
    Refused while running or waiting (`conflict`), with a running subagent task, for side
    and subagent sessions and for points with nothing after them (`invalid_params`). The
    inbox is left alone. Files are restored on request, see the next item.
    - Evidence: `cargo test --workspace` (793 passed, 0 failed, 1 ignored). New: proto
      `a_rewind_on_the_wire`, `rewind_params_on_the_wire`; `rewind` unit tests (5, incl.
      300 random logs against the definition); history, fork and `session_read` tests;
      `rewinds_do_not_slow_down_a_long_history` (32,000 events: none / 1 / 800 rewinds
      within noise); criterion bench `d1v-agent/benches/history.rs`; three e2e tests
      (next request and forks leave the undone exchange out, refusals, rewind and
      compaction in either order).
    - App side (d1vai_app, uncommitted): the transcript cuts its tail and undoes later
      in-place changes (no rebuild; replay == live, 300 random logs); Rewind (confirmation,
      message back into the composer) and in-place Edit (rewind, then send) on user
      messages; quick custom captions and thinner icons on all action buttons.
      `xcodebuild test` (Direct flags, real `d1vd`) ran 610 tests, 19 skipped, 0 failed
      apart from the known-flaky `testTaskChangedPipelineRealTime` (passed alone, twice);
      iOS Simulator build succeeds. Not yet looked at in the running app.
  - [x] Rewind restores files. `sessions.rewind` takes `restore: conversation | files |
    both` (absent: conversation, as before) and `sessions.rewind_preview` shows the outcome
    first. Only files the session changed with its edit tools go back; files changed by
    anything else are skipped with a reason. Changes by shell commands, background tasks
    and MCP tools are not recorded: they are counted and reported, never restored. A
    restore is journaled (undoable) and finished after a crash. Store migration 8.
    - Evidence: `d1v-daemon/tests/rewind_files.rs`; `cargo test --workspace` with headless
      mode merged: 924 passed, 0 failed. App: 747 tests, 0 failed, 26 skipped, incl. a real
      `d1vd`; iOS Simulator build. Not checked: Windows behaviour.
  - [x] Headless mode: `d1v agent run -p` is a thin client of `d1vd` with text, json and
    stream-json output, documented exit codes, resume, `--max-time` and `--bare`
    (`SessionInfo.bare`, store migration 7). Requests for approval are denied and reported.
    Contract: `docs/headless.md`.
    - Evidence: 18 end-to-end tests in `d1v-cli/tests/agent_run.rs` against the real daemon
      and a local fake model. Not checked: the CI example, real models, a step limit per
      session (the daemon's global 200 applies).
  - [x] MCP client: stdio and Streamable HTTP, protocol 2026-07-28 with fallback to the
    `initialize` handshake; user and project configuration, a project's server only after
    the user approved that exact definition; tools load lazily through `more_tools` and
    every call passes the permission gate; bare sessions skip project servers. Contract:
    `docs/mcp.md`.
    - Evidence: `cargo test --workspace` with all three merged: 965 passed, 0 failed (incl.
      `a_projects_mcp_server_never_starts_unattended`), against local fake servers. Open:
      OAuth, resources and prompts, a run on Windows, a real third-party server.
  - [ ] Live smoke test of the three protocols, picture passing and thinking
    replay with a real provider key.
  - [ ] Validators (`@session-runtime-qa`, `@cli-ux-qa`, `@cli-json-qa`) have not
    run yet.
  - [ ] Not built yet: hooks, native loading of skills, simulator tools, keychain storage for provider
    keys wired to the daemon, `d1vd` packaged inside the app bundle.
  - [x] `models.list` keeps no built-in model ids: PAI's list is what the key may
    call, narrowed by PAI's public catalog (`GET {origin}/api/public/models`) to
    text chat models and the newest of each series; the default model and models
    the catalog does not know stay. An endpoint whose list cannot be fetched
    offers only the model a session would default to.
    - Evidence: `cargo test --workspace` passes (`pai_picker_shows_the_newest_text_models`,
      `the_public_catalog_is_read_without_a_key_and_cached`,
      `models_list_and_the_project_environment`). One request to the live
      catalog: 119 models, 71 chat, 48 shown, `claude-opus-5-5` the only Opus.
      Not checked: `models.list` with a real PAI key, and the picker in the Mac app.

---

# Goal: Make `d1v init` environment-first, resumable, and deployment-explicit

## Current Execution

- Goal: detect an existing `D1V_PROJECT_ID` before any upload, repair only
  missing selected development integrations, and otherwise default to an
  environment-only project rather than importing local files.
- Background: local import currently waits for integration setup in one 30s
  request and implicitly queues deployment, so a timeout loses the project
  binding and causes repeated uploads.
- Selected validators: `@cli-ux-qa`, `@cli-json-qa`, `@api-backend-qa`,
  `@project-lifecycle-qa`, `@docs-adoption-qa`.
- Todo:
  - [x] Extend the existing-project integration API to provision all five
    services idempotently and report per-service status.
    - Evidence: `ensure` now accepts/returns PAI, storage, Pay, database, and
      Resend; the Rust client contract test validates the exact request body.
  - [x] Add explicit local-import deployment scheduling and separate import,
    binding, provisioning, and local `.env` synchronization.
    - Evidence: `auto_deploy=false` suppresses the local-import fallback task;
      CLI persists the binding before provider setup and syncs secrets only via
      the protected environment export endpoint.
  - [x] Redesign CLI init mode/service prompts and non-interactive flags around
    existing project detection and resume behavior.
    - Evidence: new `--mode` supports environment-only, import-auto-deploy,
      and import-no-deploy; an existing `.env` project ID bypasses the mode
      prompt and asks only about missing service keys.
  - [x] Add focused API/backend/CLI tests, docs, formatter, test, help, and
    JSON output validation with recorded evidence.
    - Evidence: `cargo fmt --all -- --check`; `cargo test` (167 CLI + 2 binary
      tests); focused API integration contract test; valid JSON init dry run;
      and backend dev-environment tests (7 passed) all passed.

### Validator Handoff

- Result: passed for repository-scoped implementation.
- Checked: existing-project detection/resume, service-key selection, all-service
  provisioning contract, import deployment selection, `.env` merge, JSON
  output, help, Rust tests, and backend development-environment tests.
- Passed: all checks above.
- Failed: none.
- Not checked: live external provisioning or GitHub import, which would create
  cloud resources.
- Risk: provider calls can outlast ordinary HTTP requests; init must retain a
  completed import binding before later provisioning errors are returned.
- Plan update: complete; CLI requests now allow up to five minutes for remote
  import/workspace creation, while provisioning failures remain resumable.

### Authentication Correction

- Result: passed.
- Checked: a real protected `d1v user info --format json` request now succeeds
  with the config credential; the original direct-upload output was the older
  installed init behavior, which did not load a token before its cloud request.
- Passed: `auth status` now loads the saved credential and verifies it against
  the API, reporting a stable `invalid` state only for explicit auth failures;
  `cargo test` passed with 168 CLI unit tests and the backend target suite
  passed with 7 tests.
- Failed: none.
- Not checked: a live `init`, because it creates provider resources.
- Risk: a revoked credential will now correctly require `d1v auth login`; the
  CLI intentionally does not delete it until a user explicitly logs out or
  completes a replacement login.

### Current Execution

- Goal: display the authenticated user's email (falling back to slug) in
  `d1v auth status` after the server validation succeeds.
- Selected validators: `@auth-state-qa`, `@cli-json-qa`, `@cli-ux-qa`.
- Todo:
  - [x] Populate the existing status identity field from `/api/user/info`.
    - Evidence: verified status uses nonempty email first and falls back to slug.
  - [x] Cover text and JSON output, then format, test, and install the CLI.
    - Evidence: focused auth suite passed (9 tests); formatter and diff checks
      passed before release installation.

## Provider usage and sign-in

Show installed CodeBuddy in usage.list with an honest unavailable status and a terminal
sign-in action. Verify usage JSON, terminal command shapes, and native macOS build.
- [x] Add installed-provider row without querying an unsupported quota service. Verified with the isolated release daemon and both usage parser tests.

## CodeBuddy after authorization

Verify the logged-in standalone CLI's model catalogue and real response through D1V.
- [x] Handle the standalone CLI's JSON event array and avoid false model rejection when discovery times out. The parser regression test passed.
- [x] Recheck a named model through the daemon and installed D1V. Both returned a real reply from hy4flash-free after authorization. The notarized local app lists 19 specific choices plus Default.

## Chrome panel model recovery

- Goal: recover after a native bridge timeout without hiding unrelated failures.
- Background: the previous load failure stays visible after reconnection and older requests can finish late.
- Validators: @session-runtime-qa with Node recovery tests, locale checks and d1v-chrome crate tests.
- [x] Discard stale model and session reads, offer Retry, and test recovery.
  - All four Node recovery tests and 33 d1v-chrome tests passed. The locale check passed for 10 languages.
  - Two local jsdom checks exercised Retry and startup with cached state followed by a fast reconnect.
    Both displayed Qwen4 without the stale timeout. No installed extension or browser was changed.
  - A new extension build is required to deliver the UI fix to Chrome Web Store users.
