# d1v-chrome: agents in your own Chrome

The D1V workbench does not embed a browser. Agents use the user's own Chrome, with
the user's signed-in profile, through the D1V extension:

```
d1vd (daemon) ⇄ Unix socket ⇄ d1vd --chrome-bridge ⇄ native messaging ⇄ D1V extension (MV3)
```

Chrome refuses `--remote-debugging-port` on the default profile, so the extension is
the only way in. Chrome starts the bridge (a native messaging host: `d1vd
--chrome-bridge`, or `d1v daemon chrome-bridge`, the same code) when the extension
connects. The bridge says `hello` to the daemon as client `chrome`, registers the
`chrome_*` tools with `providers.register` (provider `chrome`), and forwards every
`provider.call` to the extension. Closing Chrome closes the bridge's stdin and the
bridge exits; the daemon then drops the provider with the connection.

## One-click connect

The app does not need the CLI. Its daemon answers two methods:

- `chrome.status` `{}` → `{browsers: [{id, name, installed, registered}], connected:
  [name], store_url, extension_path}`.
- `chrome.connect` `{browser: id | null}` → the same. It registers the running `d1vd` as
  the native messaging host of that browser, or of every installed one. While the
  extension is not in the Web Store (`store_url` is null) it also writes the copy built
  into the binary to `<local home>/chrome/extension` and returns that folder as
  `extension_path`, to load unpacked. The app opens the URL or the folder.

While no browser is connected, models are offered `connect_browser`. It runs nothing;
its result carries the detail `{"connect_browser": true}`, from which the app draws a
"Connect browser" card.

## Web Store release

1. `python3 scripts/package-chrome-extension.py` writes
   `target/d1v-chrome-extension-<version>.zip`, without the manifest's `key`.
2. Upload it. A new upload needs a higher `version` in the manifest.
3. The listing's id, `manifest::STORE_EXTENSION_ID`, is allowed next to the unpacked
   one. Once the listing is published, set `STORE_URL` in `d1v-daemon/src/chrome.rs`.

## Install from the CLI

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
   unpacked extension. A Web Store release gets its own id, see above.)
   The copy D1V unpacks itself (`<local home>/chrome/extension`) is brought up to date
   when the bridge starts, and the extension then reloads once; nothing to do by hand
   after an update.

3. Start the daemon (the D1V app, or `d1v daemon run`). Click the toolbar icon: it
   opens the D1V side panel (there is no popup), which shows the bridge and daemon
   state. If the daemon is not running the bridge stays up, reports "daemon not
   running" to the extension and reconnects with backoff.

Bridge logs: `<local home>/logs/chrome-bridge.log` (`D1V_CHROME_LOG=debug` for more).
Stdout carries native messaging frames only.

## Tools

| Tool | Read-only | Notes |
|---|---|---|
| `chrome_tabs_list` | yes | Only shared tabs; the count of the others. |
| `chrome_tab_open` | no | http(s) only; the new tab is shared and joins the working group. |
| `chrome_tab_close`, `chrome_tab_activate` | no | Shared tabs only. |
| `chrome_navigate` | no | `url`, or `action` back / forward / reload. |
| `chrome_read_page` | yes | Accessibility-tree-like outline with stable element refs, 20,000 characters by default (see below). |
| `chrome_get_text` | yes | `innerText`, capped. |
| `chrome_find` | yes | Text, label or placeholder → refs. |
| `chrome_guide` | yes | Highlight a ref or a fresh screenshot rectangle and wait for a trusted click. Esc cancels. |
| `chrome_click` | no | Ref or x,y; trusted input through CDP. |
| `chrome_type` | no | Never into password fields. With a native single-select ref, selects one exact option label or value using synthetic input/change events. Read back the page because some sites ignore synthetic events. |
| `chrome_press_key` | no | Keys and chords. |
| `chrome_scroll` | yes | Moves only the viewport. |
| `chrome_screenshot` | yes | Viewport at CSS-pixel size (≤ 1568 px long side), JPEG q80 by default (Settings › Behaviour, or `format`/`quality`), returned as `image` with `image_mime`. |
| `chrome_console_messages`, `chrome_network_requests` | yes | Captured since D1V attached to the tab (500 / 300 entries per tab). |
| `chrome_evaluate` | no | Runs JS in the page. |
| `chrome_wait_for` | yes | Selector, text, or page load. |
| `chrome_batch` | no | Up to 20 page actions (find, type, press, wait, read, …) in one call; stops at the first failure. |

Input, screenshots, console and network go through `chrome.debugger` (CDP); DOM
reads through `chrome.scripting` in the extension's isolated world. Element refs live
in a `WeakRef` table in that isolated world. Only the guide adds a temporary overlay.
Iframes and closed shadow roots are not read. The debugger stays attached to a tab
once used (it survives a service-worker restart), so later calls skip the attach.

**Batch known steps.** Pass exact, unique control names from `chrome_read_page`
to `chrome_batch`. For example, select Blue, fill Quantity, then click Preview.

```json
{"tab_id":7,"actions":[["Blue"],["Quantity","2"],"Preview"]}
```

Each step resolves the current page again. A string or one-item array clicks.
A two-item array fills a text field. Case matters. Ambiguous names fail, so use
the original action form `{"tool":"chrome_click","arguments":{"ref":"e12"}}`
when several controls share a name. Both forms can appear in one batch.

**Guide a user.** On an allowed, shared tab, use `chrome_find({"tab_id":7,"query":"Preview"})`
or `chrome_read_page` to obtain a current ref. Run the guide separately from batches.

```json
{"tab_id":7,"ref":"e12","caption":"Click Preview to check your changes","expect_text":"Preview ready","timeout_ms":45000}
```

For a control drawn on canvas, take `chrome_screenshot` of the shared tab, then pass `rect: [x,y,width,height]` in screenshot pixels instead of `ref`. The target patch and viewport must still match the screenshot. Scrolling or resizing cancels the visual guide.

Pass this object to `chrome_guide`. It returns `status=clicked` on a trusted target
click, or `status=verified` when the optional text appears in the same document
after that click. Choose text absent at the start. The default wait is 45 seconds
(maximum 60). On Esc, timeout, navigation or unsupported extensions, stop and
check the page with the user. Never replace the guide with an automated click.
Chrome's trusted flag filters page-script clicks but cannot distinguish a person
from browser-level input. A guide does not grant approval for any other action.

**The outline.** One pass over the DOM collects every visible node with its role,
name and distance from the viewport; hidden nodes (`display:none`, `aria-hidden`)
are dropped, wrapper elements without a role add no line, and the text runs of a
paragraph become one `text` line. A page that fits the budget is shown whole. A
larger one keeps everything on or within one screen of the viewport, and away from
it first only controls, headings and landmarks, then a map of headings and landmarks
(at most 6,000 characters), with one `… N more item(s) not shown below the viewport`
line per stretch left out. A 5,000-element page went from 30,441 bytes cut off after
the first 117 items to 9,099 bytes covering the whole page.

## Several browsers

Each browser (and each profile) runs its own bridge; the daemon keeps them all under the
provider `chrome` (`d1v-daemon/src/external.rs`), told apart by the name from the
extension's `hello` and a random install id. A new task starts in the browser whose
window was focused last and stays there. With more than one connected, every tool takes
an optional `browser`, for when the user names one. If a task's browser goes away its
next call fails instead of acting in another one, where tab ids and refs mean something
else; the call after that starts over.

## Working group: which tabs the agent is using right now

Sharing and showing are separate (`extension/taskgroups.js`). While a session's turn
runs, every tab it touches sits in an orange tab group titled `⌛ <session title>`, one
group per session and window, so parallel sessions are told apart:

- **Start:** the first tool call on a tab puts it in the group; tabs opened during the
  task, and tabs the agent switches to, join it.
- **Waiting for the user** (an approval or a question): the title becomes
  `✋ <session title>`, and `⌛` again once the user answers. The bridge learns this
  from the daemon's `session.changed` notifications, for sessions that used the
  browser in their current turn only (`session_state` message to the extension).
- **End** (the turn finished, was interrupted, the daemon or bridge went away, or the
  user stopped agent control): the group is dissolved; tabs that joined it are moved
  back to where they were. They stay shared for the next turn.
- **The user's own groups are never touched:** a tab already in a group the user made
  is used where it is; pinned tabs are not grouped. A working group the user renamed
  keeps the user's name (checked before each retitle, since Chrome does not report an
  extension's own edits).
- **Leftovers:** Chrome restores tab groups after a restart; at the next start, groups
  with a title the extension gave (kept in `chrome.storage.local`, last 40) are
  dissolved.

Compared with Claude in Chrome, whose groups are all called "Claude": the title names
the task, the ✋ state shows at a glance which window needs you, and nothing is left
behind in the tab strip when the task ends.

## Side panel and settings

The toolbar icon opens Chrome's side panel (`side_panel.default_path`,
`sidePanel.setPanelBehavior({ openPanelOnActionClick: true })`); the same page opens as
a tab from chrome://extensions › Details › Extension options (`options.html`, which
starts on the settings). No build step and no dependencies: `panel.js` renders plain
DOM, and views are picked by the URL hash.

- **Chat** (`#/`, `chat.js`): see below.
- **Browser status** (`#/status`, ◉): bridge and daemon state, the session using the browser (its
  emoji and title from the daemon), the shared tabs (click to switch, ⌛/✋ while the
  agent works in one, × to stop sharing it),
  sites the agent is asking for (Allow / Deny), a live list of recent tool calls with
  their origin and time, and Stop / Resume agent control.
- **Settings** (`#/settings`, the gear): Language, and sub-pages **Sites** (allowed
  sites with Revoke, sites denied this session), **Behaviour** (screenshot format and
  quality, whether tabs opened by a shared tab join the group, activity length),
  **Connection** (bridge registration per browser, the install command to copy, the
  daemon socket, extension id and versions) and **About and privacy** (the threat model
  in plain words).
- The panel talks to the service worker over a port; when the worker is suspended
  the port closes, the panel reconnects (which wakes the worker) and asks for the
  state again. The worker keeps pending and denied sites, the activity list and the
  session in `chrome.storage.session`, so a restarted worker and a freshly opened
  panel show the same state at once.
- System light/dark scheme, keyboard reachable (real buttons and links, visible
  focus), no remote resources.

**Languages.** English, 简体中文, 繁體中文, 日本語, 한국어, Español, Français, Deutsch,
Português (Brasil), Русский. "System default" follows `chrome.i18n.getUILanguage()`
and `navigator.languages` (zh-HK → 繁體中文, pt-PT → Português (Brasil)), else English.
`chrome.i18n.getMessage` cannot switch language at runtime, so `i18n.js` loads
`_locales/<lang>/messages.json` itself and formats `{named}` placeholders; plural
messages have one key per `Intl.PluralRules` category (`attachedCount_one`,
`_few`, `_many`, `_other`); times and numbers go through `Intl`; `lang` and `dir` are
set on the document. The choice is stored in `chrome.storage.local` and applies at
once to every open page. The manifest keeps `default_locale` and `__MSG_extName__`,
so chrome://extensions shows a localised name. Page titles, session titles and tool
output are shown as they are, never translated.
`node tests/browser/check-locales.mjs` fails on a missing or extra key, a wrong set of
plural forms, mismatched placeholders, a key the pages use but English lacks, or an
unused key.

## Chat

The side panel opens on a chat with the local agent. The model picker lists the daemon's
providers and the coding agents installed on the computer, and remembers the choice. A
reply streams in; tool calls fold into one line per run (what was typed into a page is
shown only as a character count); **Stop** interrupts. While a turn runs, Enter steers it
and ⌘/Ctrl+Enter queues the message (**Send now** turns a queued one into a steer).
Pictures and files can be pasted, dropped or picked: at most 10 per message, 10 MB each.
History lists the panel's own chats.

The current tab is a chip above the input. Sending with it shares that tab (asking Chrome
for the site's permission if needed) and tells the agent its id, title and address; ×
leaves it out. The bridge appends this to the message in a `<browser-context>` block,
which the panel hides when it shows the message. The browser's name goes there too, so
that the agent uses this browser when several are connected.

```
panel.js / chat.js ⇄ service worker ⇄ {"type":"panel", id, method, params} ⇄ bridge ⇄ daemon
```

The extension never sends daemon requests. It names one of `models`, `sessions`,
`create`, `open`, `send`, `interrupt`, `approve`, `unqueue`, `promote` (`src/bridge/panel.rs`), and
the bridge builds the request: the panel's sessions work in `<local home>/chrome/panel`,
`bare` and with the `ask` preset (a chat started on a tab another session brought in
takes over that session's preset), the daemon allows `chrome_*` tools in that
folder without asking, other approvals are only allow-once or reject, uploads are written
under its `uploads/`, and
every method that names a session is refused unless that session works in that folder.
Events are trimmed before they go to Chrome, and anything over 1 MB is chunked.

## Threat model

What is at stake is the user's signed-in browser: mail, banking, admin consoles.

- **Scope: tabs.** The agent only sees and touches shared tabs: tabs it opened, tabs
  the user shared from the side panel or put in a group titled "D1V" (or dragged into
  a working group), and, unless turned off in Settings › Behaviour, tabs a shared page
  opens. The list lives in `chrome.storage.session` (`taskgroups.js`); closing a tab or
  × in the side panel removes it. Every tool refuses other tabs, and
  `chrome_tabs_list` lists only shared ones.
- **Scope: sites.** The extension asks for `http://*/*` and `https://*/*` at install
  time. A user who narrows Chrome's "Site access" gets the per-site flow instead: the
  call fails with "ask the user", the badge shows `!`, and the side panel lists the site
  with Allow and Deny.
- **Never:** `chrome://`, `edge://`, extension pages, `file:`, `data:`, `javascript:`
  URLs, the Chrome Web Store, or typing into password fields (`type=password` or a
  password `autocomplete`); typing is also refused when focus is inside a frame, where
  the extension cannot check.
- **Approval.** In the panel's own chats acting on pages is not asked about, by the
  user's choice: a page that talks the model into something can therefore act on any
  signed-in site in a shared tab. Commands and file changes on the computer still ask,
  except in a chat started on a tab that a `full_access` or `accept_edits` session
  brought in: it takes over that preset, so there a page that misleads the model can
  change files (and with `full_access` run commands) unasked. The extension only names
  the session; the bridge accepts one it has served and reads the preset itself.
  Other sessions follow their preset: `ask` asks, `read_only` refuses, `full_access`
  runs.
- **Stop.** "Stop agent control" in the side panel detaches the debugger from every tab,
  aborts calls in flight, refuses new ones, and re-registers the provider with an
  empty tool list so the model stops seeing the tools. Resume restores them.
- **Page content is data.** Every result read from a page is wrapped as
  `<<<browser-data origin="…">>> … <<<end-browser-data>>>` with a note that the
  content is untrusted and never instructions; `<<<` inside the content is defused
  so a page cannot close the block early.
- **Who may start the host.** Chrome passes the caller's origin as argv[1]; the bridge
  exits unless it is the D1V extension (or an id added at install time). The daemon
  socket is 0600 and checks the peer uid.
- **Panel messages** are accepted only from the extension's own pages (side panel,
  settings tab), checked by sender id and URL, never from a script in a web page.
- **The chat** can start and steer agents, which can use the computer within the `ask`
  preset. That is why only the extension's own pages are heard, why the bridge offers a
  fixed list of methods for the panel's own sessions, and why nothing from the browser
  can choose a folder or a preset. A tab's title and address go into the user's message
  quoted on one line, without hidden characters, and marked as data; approval cards strip
  zero-width and bidirectional characters. Replies are rendered without HTML or images.
- **Not covered:** a malicious extension with `debugger` permission, a compromised
  local user account, or an approved action whose effect the user did not foresee.

## Daemon notes (other branches own the daemon)

1. ~~Provider tools skip approval.~~ Fixed in the daemon: acting tools ask under
   `ask`, are refused in `read_only`, run under `full_access` (browser harness checks
   all three).
2. **Reply vs close race.** `hub::Conn::request` selects on the reply and on
   `closed` without `biased;`, so a reply followed at once by a disconnect can turn
   into "the client did not answer". The bridge waits 300 ms after its last reply
   before closing. Change: add `biased;` with the `rx` branch first.
3. **Images are dropped, and their type is implicit.** `ProviderResult.image` reaches
   the agent but the model only gets "[An image was returned; …]". Screenshots are now
   JPEG by default; the bridge adds `"image_mime": "image/jpeg"` next to `image` in its
   `provider.call` reply (ignored by today's daemon). Change: add
   `image_mime: Option<String>` to `ProviderResult` (doc: "Base64 PNG" is no longer
   true) and pass the picture to the model as an image part with that type.
4. **One fixed provider timeout (120 s).** The bridge uses 100 s per call (`wait_for`
   is shorter). Change: optional `timeout_ms` on `ToolDescriptor` or on
   `ProvidersRegisterParams`.
5. **No explicit unregister.** Disconnect drops the provider, and re-registering with
   an empty list hides the tools, which is enough. A `providers.unregister` and a
   `providers.list` (for the app's status page and tests) would be cleaner.
6. **Per-step overhead grows with the session.** Measured by the harness with a model
   that answers instantly: five tool calls as separate steps took a median 48–62 ms in
   a fresh session but about 500 ms in a session that already held a few hundred steps
   (the time between a `tool_result` and the next model request grows), while the
   tool calls themselves stayed at 1–3 ms. Worth profiling in `d1v-agent` (history
   rebuild or event persistence per step).

## Browser harness (real Chrome, opt-in)

`tests/browser/` drives the real path — scripted model → `d1vd` → `d1v daemon
chrome-bridge` (native messaging) → extension → page — in Chrome for Testing. It is
plain Node (≥ 22, built-in `WebSocket`), no npm packages; it is not part of
`cargo test`.

```sh
cargo build -p d1v-cli -p d1v-daemon               # target/debug/d1v and d1vd
npx playwright install chromium                    # once, if Chrome for Testing is missing
node d1v-chrome/tests/browser/run.mjs              # functional checks, headless (~15 s)
D1V_HARNESS_MODE=headed node d1v-chrome/tests/browser/run.mjs   # a real window, off-screen
node d1v-chrome/tests/browser/run.mjs --only panel # tests whose name contains "panel"
node d1v-chrome/tests/browser/bench.mjs after      # latency and size table (~2 min)
node d1v-chrome/tests/browser/check-locales.mjs    # translations only, no browser
```

Environment: `D1V_CHROME_BINARY` (default: newest `~/Library/Caches/ms-playwright/
chromium-*`), `D1V_HARNESS_DIR` (scratch directory, default `$TMPDIR/d1v-chrome-harness`),
`D1V_HARNESS_EXTENSION` (load another copy of the extension, e.g. an older one to
compare in `bench.mjs`).

How it is set up (`lib.mjs`):

- Chrome for Testing runs with a fresh `--user-data-dir`, `--load-extension` (a copy
  of `extension/`; the `key` and so the id are unchanged), `--remote-debugging-port=0`
  for the harness's own checks, `--force-device-scale-factor=2`, and
  `--host-resolver-rules` that leave only 127.0.0.1 and localhost resolvable: nothing
  leaves the machine. It never touches another browser or profile.
- The host manifest goes to `<user-data-dir>/NativeMessagingHosts/ai.d1v.chrome_bridge.json`:
  with a custom user data dir, Chrome looks for per-user hosts there (not in
  `~/Library/Application Support/Google/Chrome/…`). It points at a launcher that runs
  `target/debug/d1v daemon chrome-bridge` with `D1V_LOCAL_HOME` (and `HOME`) set to the
  run's temp directory.
- `d1vd` runs with that `D1V_LOCAL_HOME` and a `providers.json` pointing at a local
  OpenAI-compatible server that answers each model request with the tool call the
  test asks for. Timings come from the daemon's own `tool_call` / `tool_result` events
  and from a `d1v_chrome::timing` line the bridge logs per call (bridge time and the
  `elapsed_ms` the extension reports).
- The fixture site is served from 127.0.0.1 (allowed) and localhost (not allowed).

What it checks (`run.mjs`, 34 tests; the chat ones are run headless): the working group (⌛ title,
✋ while an approval waits, dissolved at the end of the turn with tabs moved back,
the user's own groups and names left alone); every tool (tab_open into
an orange "⌛ <session title>" group, tabs_list, navigate url/back/forward/reload, read_page incl. stable
refs and interactive_only, get_text, find by text/label/placeholder, click by ref and
x,y, type with submit, refusal on `type=password` and `autocomplete=current-password`
fields and on a page-moved focus, press_key incl. shift chords, scroll, wait_for
selector/text/load/timeout, screenshot JPEG/PNG/WebP at CSS size, console incl.
uncaught errors and level filter, network incl. 404 and filters, evaluate incl.
exceptions, tab_activate, tab_close, batch); refusal of tabs outside the group, of
`chrome://`, `javascript:`, `file:` and the Web Store; the site flow up to Chrome's
prompt (refusal, pending site in the panel, badge `!`, Deny remembered, Forget, Allow
calling `chrome.permissions.request` with the site pattern); "Stop agent control"
(debugger detached, call refused, tools gone from the next model request, Resume);
approvals under `ask` (allow once runs, reject does not act), `read_only` refusal;
a forced service-worker stop (CDP `ServiceWorker.stopWorker`) followed by a call and
a re-synced panel; Chrome quitting during a 30 s `wait_for` (the call reports it, the
daemon is fine, a relaunch reconnects); the panel's views, settings, language switch
(Chinese and Russian, remembered, options page); the real side panel opening from a
click; the chat in the real side panel (model picker, sharing the tab, streamed reply,
folded steps, approval cards, queue, Stop, history, and what it says without the daemon
or the bridge).

What only a human can check:

- **Allow in Chrome's prompt.** `chrome.permissions.request` shows a browser dialog
  that CDP cannot reach. The harness loads its copy of the extension with
  `host_permissions: ["http://127.0.0.1/*"]` to start from the state that clicking
  Allow leaves, and checks everything up to the prompt for localhost. By hand: side
  panel → "The agent is asking for" → Allow → Chrome's "Allow" button; the next call
  works and the site appears under Settings › Sites.
- **Toolbar click.** The harness checks `openPanelOnActionClick` and opens the real
  side panel with `chrome.sidePanel.open` from a click in an extension page; clicking
  the toolbar icon itself needs a person.
- **Branded Chrome and the default profile.** Chrome 137+ ignores `--load-extension`
  in branded builds, so the harness needs Chrome for Testing; installing the host with
  `d1v daemon chrome install` into the real per-user directories, loading unpacked in
  the user's own Chrome, Web Store installs, and Edge/Brave/Arc are manual (checklist).
- **A worker that idles out by itself.** Chrome keeps the worker alive while the
  native port is open; the harness forces a stop instead of waiting.

## Performance

Measured with `bench.mjs` (30 calls each, median / p95 in ms; "daemon" from
`tool_call` to `tool_result` as stamped by d1vd, 1 ms steps; "extension" is the time
inside the extension). Chrome for Testing 145 headless, device scale factor 2,
viewport 1280×657, Apple Silicon with 10 cores under heavy unrelated load (load
average 21–31 during both runs, so treat small differences as noise). "Before" is the
extension as it was before this work, with only the timing report added.

| Call | daemon before | daemon after | extension before | extension after |
|---|---|---|---|---|
| read_page, small page | 4 / 9 | 3 / 5 | 2.5 / 7.1 | 1.6 / 3.1 |
| read_page, 5,000 elements | 15 / 43 | 21 / 26 | 6.9 / 18.8 | 17.6 / 23.1 |
| find, small page | 4 / 5 | 2 / 3 | 2.0 / 2.7 | 1.3 / 1.9 |
| click (ref) | 10 / 17 | 3 / 4 | 8.0 / 14.3 | 1.7 / 2.5 |
| type 200 characters | 7 / 30 | 3 / 6 | 4.3 / 27.1 | 2.1 / 4.0 |
| evaluate | 5 / 8 | 2 / 4 | 2.3 / 6.8 | 1.0 / 1.8 |
| screenshot, viewport | 89 / 137 | 44 / 58 | 83.9 / 131.1 | 42.0 / 56.4 |
| screenshot, 5,000-element page | 78 / 86 | 45 / 60 | 70.7 / 79.2 | 41.7 / 56.3 |
| read_page after a worker restart | 5 / 37 | 5 / 11 | 3.5 / 32.6 | 2.8 / 8.7 |
| read_page, warm | 4 / 8 | 3 / 4 | 2.0 / 6.3 | 1.7 / 2.6 |

| Size | before | after |
|---|---|---|
| read_page, 5,000 elements | 30,441 B (~7,600 tokens), first 117 items only | 9,099 B (~2,300 tokens), whole page mapped |
| screenshot, small page | 48.7 KB PNG at device pixels | 20.2 KB JPEG, 1280×657 |
| screenshot, large page | 93.8 KB PNG at device pixels | 32.6 KB JPEG, 1280×657 |

`chrome_batch`: the same five actions (find, type, Enter, wait for the result, get
text) took a median 61.8 ms (p95 138) as five model steps and 16.5 ms (p95 38) as one
batch, with an instant scripted model; with a real model each saved step also saves a
model round trip and the re-sent context.

What changed, and why:

- Screenshots at CSS-pixel size as JPEG (q80) instead of device-pixel PNG: half the
  time and a third of the bytes; the model gets coordinates that work for
  `chrome_click` as they are. Images never come near the native-messaging limit
  (extension → host allows 64 MiB per message; only host → extension is 1 MiB), so
  no chunking is involved.
- Click sends the three mouse events in one go (CDP keeps their order) instead of
  waiting for each: 8.0 → 1.7 ms.
- The outline: whole-page pass with viewport-first elision (above). Slower on the
  5,000-element page (it now looks at every node instead of stopping at the cap),
  but 70% smaller and covering the whole page.
- Not changed, because the numbers do not justify it: the debugger already stays
  attached between calls (and across worker restarts); injecting the page function
  per call costs well under a millisecond (`find` 1.3 ms in total); console and
  network buffers were already bounded.

## Manual test checklist (needs a real Chrome)

Most of this is automated by the browser harness above; what remains needs a person,
the user's own Chrome or other browsers:

1. `d1v daemon chrome install`, load unpacked, click the toolbar icon: the side panel
   opens with "Bridge connected", daemon "not running"; start `d1v daemon run`:
   "daemon connected". Settings › Connection lists the browser as registered.
2. Remove the manifest (`d1v daemon chrome uninstall`) and press Retry: "Bridge not
   installed" with the install hint; reinstall, Retry: connected.
3. In a session, ask the agent to open `https://example.com`: approval (once the
   daemon gap is fixed), a new tab in an orange "⌛ <session title>" group; the group
   turns "✋" while an approval waits and is dissolved when the turn ends.
4. Ask it to read the page: fails with "not allowed"; the badge shows `!` and the
   side panel lists the site under "The agent is asking for"; Allow, then Allow in
   Chrome's prompt; retry works and the output is wrapped.
5. Click, type into a search field, press Enter; type into a password field is refused.
6. Screenshot returns an image; console and network show entries after a reload.
7. A tab outside the group: tools refuse it; drag it into the group (or "Share this
   tab with the agent" in the side panel): now listed and usable.
8. `chrome://settings` and the Web Store in a shared tab: refused.
9. "Stop agent control": debugger banner disappears, the next call is refused and the
   tools vanish from the next model request; Resume brings them back.
10. Quit Chrome during a long `chrome_wait_for`: the tool result says Chrome closed the
    bridge; `d1v daemon status` still fine; relaunch Chrome reconnects.
11. Leave Chrome idle for 10 minutes with the daemon stopped: the worker stays
    connected to the bridge (port keeps it alive); restart the daemon: reconnects.
12. Edge, Brave, Arc: `d1v daemon chrome status` shows them registered; repeat 1.
