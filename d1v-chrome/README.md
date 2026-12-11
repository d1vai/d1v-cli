# d1v-chrome: agents in your own Chrome

The D1V workbench does not embed a browser. Agents use the user's own Chrome, with
the user's signed-in profile, through the D1V extension:

```
d1vd (daemon) ⇄ Unix socket ⇄ d1v daemon chrome-bridge ⇄ native messaging ⇄ D1V extension (MV3)
```

Chrome refuses `--remote-debugging-port` on the default profile, so the extension is
the only way in. Chrome starts the bridge (a native messaging host) when the extension
connects. The bridge says `hello` to the daemon as client `chrome`, registers the
`chrome_*` tools with `providers.register` (provider `chrome`), and forwards every
`provider.call` to the extension. Closing Chrome closes the bridge's stdin and the
bridge exits; the daemon then drops the provider with the connection.

## Install

1. Build or install `d1v`, then register the host with your browsers:

   ```sh
   d1v daemon chrome install          # Chrome, Beta/Dev/Canary, Chromium, Edge, Brave, Arc
   d1v daemon chrome status           # per-browser state; --format json for scripts
   d1v daemon chrome uninstall        # removes every manifest and the launcher
   ```

   `install` writes `ai.d1v.chrome_bridge.json` into each detected browser's per-user
   `NativeMessagingHosts` directory (`--all-browsers` for all of them) and a launcher
   script under `<local home>/chrome/chrome-bridge` that runs
   `d1v daemon chrome-bridge`. Chrome cannot pass arguments to a host, hence the script.

2. Load the extension: `chrome://extensions` → Developer mode → Load unpacked →
   `d1v-chrome/extension`. The manifest carries a fixed public `key`, so the unpacked
   id is always `pmgjgahooincifekbjadabibajipjdnc`, the only origin the host manifest
   allows. (The private half of that key pair was discarded; it is never needed for an
   unpacked extension. A Web Store release gets its own id: add it with
   `d1v daemon chrome install --extension-id <id>` and to `EXTENSION_ID`.)

3. Start the daemon (the D1V app, or `d1v daemon run`). The popup shows the bridge and
   daemon state. If the daemon is not running the bridge stays up, reports
   "daemon not running" to the extension and reconnects with backoff.

Bridge logs: `<local home>/logs/chrome-bridge.log` (`D1V_CHROME_LOG=debug` for more).
Stdout carries native messaging frames only.

## Tools

| Tool | Read-only | Notes |
|---|---|---|
| `chrome_tabs_list` | yes | Only shared tabs; the count of the others. |
| `chrome_tab_open` | no | http(s) only; the new tab joins the "D1V" group. |
| `chrome_tab_close`, `chrome_tab_activate` | no | Shared tabs only. |
| `chrome_navigate` | no | `url`, or `action` back / forward / reload. |
| `chrome_read_page` | yes | Accessibility-tree-like outline with element refs, capped. |
| `chrome_get_text` | yes | `innerText`, capped. |
| `chrome_find` | yes | Text, label or placeholder → refs. |
| `chrome_click` | no | Ref or x,y; trusted input through CDP. |
| `chrome_type` | no | Never into password fields. |
| `chrome_press_key` | no | Keys and chords. |
| `chrome_scroll` | yes | Moves only the viewport. |
| `chrome_screenshot` | yes | PNG of the viewport, returned as `image`. |
| `chrome_console_messages`, `chrome_network_requests` | yes | Captured since D1V attached to the tab. |
| `chrome_evaluate` | no | Runs JS in the page. |
| `chrome_wait_for` | yes | Selector, text, or page load. |

Input, screenshots, console and network go through `chrome.debugger` (CDP); DOM
reads through `chrome.scripting` in the extension's isolated world. Element refs live
in a `WeakRef` table in that isolated world, so the page DOM is never modified.
Iframes and closed shadow roots are not read.

## Threat model

What is at stake is the user's signed-in browser: mail, banking, admin consoles.

- **Scope: tabs.** The agent only sees and touches tabs in a tab group titled "D1V":
  tabs it opened, or tabs the user dragged into the group (or shared from the popup).
  Every tool refuses other tabs, and `chrome_tabs_list` lists only shared ones.
- **Scope: sites.** The extension has no host access at install time
  (`optional_host_permissions`, nothing in `host_permissions`). Every page tool checks
  that the user allowed the tab's site in the popup (`chrome.permissions.request`,
  which needs a click). When the agent hits an unallowed site the call fails with
  "ask the user", and the popup shows the site with an Allow button.
  *Trade-off:* asking per site costs the user a click for each new site, and the
  `debugger` permission could technically reach any page anyway. We still chose
  runtime grants because the allow list is then enforced by Chrome for
  `chrome.scripting` and by our code for CDP, the user can see and revoke it, and an
  install-time `<all_urls>` grant would silently cover every signed-in site.
- **Never:** `chrome://`, `edge://`, extension pages, `file:`, `data:`, `javascript:`
  URLs, the Chrome Web Store, or typing into password fields (`type=password` or a
  password `autocomplete`); typing is also refused when focus is inside a frame, where
  the extension cannot check.
- **Approval.** Tools that act (open, close, activate, navigate, click, type, press,
  evaluate) are registered with `read_only: false`, so read-only subagents never get
  them and the daemon's approval flow can gate them. See the gap below: today the
  daemon does not gate provider tools yet.
- **Stop.** "Stop agent control" in the popup detaches the debugger from every tab,
  aborts calls in flight, refuses new ones, and re-registers the provider with an
  empty tool list so the model stops seeing the tools. Resume restores them.
- **Page content is data.** Every result read from a page is wrapped as
  `<<<browser-data origin="…">>> … <<<end-browser-data>>>` with a note that the
  content is untrusted and never instructions; `<<<` inside the content is defused
  so a page cannot close the block early.
- **Who may start the host.** Chrome passes the caller's origin as argv[1]; the bridge
  exits unless it is the D1V extension (or an id added at install time). The daemon
  socket is 0600 and checks the peer uid.
- **Popup messages** are accepted only from the extension's own pages, never from a tab.
- **Not covered:** a malicious extension with `debugger` permission, a compromised
  local user account, or an approved action whose effect the user did not foresee.

## Daemon gaps (other branches own the daemon)

1. **Provider tools skip approval.** `d1v-agent` runs `Action::External` calls
   straight through `services.external.call` without the permission gate, whatever
   `read_only` says. The test `an_acting_tool_asks_for_approval_first` is `#[ignore]`d
   until this lands. Change: in `d1v-agent/src/agent.rs` `call_tool`, for
   `Action::External` whose descriptor has `read_only == false`, build an
   `Approval { tool, summary: "<tool> on <arguments>", subject: arguments JSON, .. }` and
   call `services.approver.request(..)` first (as `d1v_tools::gate::authorize` does),
   returning `gate::refusal` unless it allows. A grant pattern per tool and origin
   (`chrome_click:https://example.com`) would make "always allow" useful.
2. **Reply vs close race.** `hub::Conn::request` selects on the reply and on
   `closed` without `biased;`, so a reply followed at once by a disconnect can turn
   into "the client did not answer". The bridge waits 300 ms after its last reply
   before closing. Change: add `biased;` with the `rx` branch first.
3. **Images are dropped.** `ProviderResult.image` reaches the agent but the model only
   gets "[An image was returned; images are not shown to the model yet.]".
   Change: pass the PNG to the model as an image part (and store it in `blobs/`).
4. **One fixed provider timeout (120 s).** The bridge uses 100 s per call (`wait_for`
   is shorter). Change: optional `timeout_ms` on `ToolDescriptor` or on
   `ProvidersRegisterParams`.
5. **No explicit unregister.** Disconnect drops the provider, and re-registering with
   an empty list hides the tools, which is enough. A `providers.unregister` and a
   `providers.list` (for the app's status page and tests) would be cleaner.

## Manual test checklist (needs a real Chrome)

The extension could not be loaded into a real browser where this was built; the Rust
side is tested end to end against a real daemon with a fake extension, and the page
script was exercised in a Chromium page. Check by hand:

1. `d1v daemon chrome install`, load unpacked, open the popup: "Bridge connected",
   daemon "not running"; start `d1v daemon run`: "daemon connected".
2. Remove the manifest (`d1v daemon chrome uninstall`) and press Retry: "Bridge not
   installed" with the install hint; reinstall, Retry: connected.
3. In a session, ask the agent to open `https://example.com`: approval (once the
   daemon gap is fixed), a new tab in a cyan "D1V" group.
4. Ask it to read the page: fails with "not allowed"; popup badge shows `!` and the
   site under "The agent is asking for"; Allow; retry works and the output is wrapped.
5. Click, type into a search field, press Enter; type into a password field is refused.
6. Screenshot returns an image; console and network show entries after a reload.
7. A tab outside the group: tools refuse it; drag it into the group (or "Share with
   agent" in the popup): now listed and usable.
8. `chrome://settings` and the Web Store in a shared tab: refused.
9. "Stop agent control": debugger banner disappears, the next call is refused and the
   tools vanish from the next model request; Resume brings them back.
10. Quit Chrome during a long `chrome_wait_for`: the tool result says Chrome closed the
    bridge; `d1v daemon status` still fine; relaunch Chrome reconnects.
11. Leave Chrome idle for 10 minutes with the daemon stopped: the worker stays
    connected to the bridge (port keeps it alive); restart the daemon: reconnects.
12. Edge, Brave, Arc: `d1v daemon chrome status` shows them registered; repeat 1.
