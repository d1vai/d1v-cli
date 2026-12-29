# Cloud Computer: controlling local sessions from other devices

A user turns their computer into a "cloud computer" in the desktop app. Phones and tablets signed
in to the same D1V account can then use the computer's local sessions: read, send, approve, pick
the model and the permission mode, start new sessions. The work keeps running on the computer.

```
iPhone / iPad ──wss──> relay (Cloudflare) <──wss, outbound── d1vd on the computer
      └──────────── Noise_KK, end to end ───────────────┘
```

Rules that never bend:

1. Off by default. Turning it on, letting a device in and changing what a device may do happen on
   the computer only (the Unix socket / named pipe), never through the relay.
2. Whether a connection is remote is decided by the channel it came in on, never by the client
   name in `hello`.
3. What a remote connection may call is an allowlist. A method that is not listed is refused.
4. The relay forwards ciphertext. It never sees session content and stores none.
5. The computer opens no port.

## 1. Identities

- Computer and phone each own a Curve25519 key pair. The private key stays in `remote.json` (mode
  0600) on the computer and in the Keychain on the phone.
- `host_id` / `device_id` = first 32 lowercase hex characters of SHA-256(public key, 32 raw bytes).
  Whoever receives a public key checks that it matches the id.
- Binary values in JSON are standard base64 with padding.

## 2. Relay

Worker `d1v-relay`, `https://relay.d1v.ai`, source in `relay/`. One Durable Object per D1V account
(`idFromName("u:" + account_id)`), using the WebSocket Hibernation API.

A **user token** is the app's D1V login token. The Worker checks it with
`GET {BACKEND_URL}/api/user/cloud-computer` (`Authorization: Bearer`) and takes the user's `id` as
`account_id`. The answer is an envelope `{code, message, data}` with `data` =
`{id, plan, max_computers, enforced}` (see "Plan limit"); 401, 403 or a `code` other than 0/200 is a
refusal, any other status means the backend cannot answer (502). Positive answers are cached in the isolate for 60 s
(10 s while `enforced`, so an upgrade shows soon) under the token's SHA-256. Tokens are never logged and never accepted in a query string.

A **host token** is `hst_<account_id>_<host_id>_<43 base64url chars>`. The object stores only its
SHA-256. It can do one thing: connect as that computer (and withdraw it).

| Call | Auth | Meaning |
|---|---|---|
| `GET /health` | none | `{"ok":true}` |
| `POST /v1/hosts` `{host_id, name, platform, public_key}` | user | Registers the computer (again: replaces its token). → `{host_token, account_id}` |
| `GET /v1/hosts` | user | `{hosts:[{host_id, name, platform, public_key, online, last_seen_at, paused}], limit:{plan, max_computers, enforced}}` |
| `POST /v1/hosts/{host_id}/use` | user | Puts this computer first, so it is one of those the plan covers. → `{}` |
| `DELETE /v1/hosts/{host_id}` | user or that host's token | Forgets it and closes its connections |
| `PUT /v1/devices/{device_id}` `{name, platform, model}` | user | A phone says it is signed in. → `{}` |
| `DELETE /v1/devices/{device_id}` | user | Signed out |
| `GET /v1/host` (WebSocket) | host token | The computer's connection. A newer one replaces the older (close 4409) |
| `GET /v1/client?host_id=&device_id=` (WebSocket) | user | A phone's connection to one computer. 404 `unknown_host`, 402 `host_paused`, 503 `host_offline` before the upgrade (checked in that order) |

Errors: `{"error": "<code>", "message": "<English>"}` with codes `unauthorized` 401, `bad_request`
400, `unknown_host` 404, `host_paused` 402, `host_offline` 503, `too_many` 429, `backend_unavailable` 502.
Limits: 16 hosts and 32 devices per account, 16 client connections per host, names cut to 80
characters, WebSocket messages up to 128 KiB (larger: close 1009). `last_seen_at` is Unix ms.

**Computer side**, JSON text frames:

- relay → host: `{"t":"open","c":"<conn>","device_id":"…"}`, `{"t":"msg","c":"…","d":"<string>"}`,
  `{"t":"close","c":"…"}`, `{"t":"devices","devices":[{device_id,name,platform,model,last_seen_at}]}`
  (on connecting and after every change),
  `{"t":"plan","paused":false,"plan":"free","max_computers":1}` (on connecting and when one of these
  changes; not sent before the account's limit is known).
- host → relay: `{"t":"msg","c":"…","d":"<string>"}`, `{"t":"close","c":"…"}`.

**Phone side**: every text frame is the `d` string itself, both ways. When the computer goes away
its phones are closed with 4410; a phone closed by the computer gets 4403; when a computer becomes
paused its phones are closed with 4402.

Keep-alive: both sides send the text frame `ping` every 25 s; the object answers `pong` through
`setWebSocketAutoResponse`, so it is not woken. Neither is forwarded.

### Plan limit

The D1V plan says how many computers an account can use from other devices: Free 1, Build 3,
Launch 10 (`docs/architecture/plans-and-entitlements.md` in the server repository is the source).
Phones are not limited by plan.

- Every checked user token brings the account's `{plan, max_computers, enforced}`; the object stores
  the latest. Nothing is pushed by the backend: a plan can end with no event, and every use of a
  computer from a phone starts with a user token, so asking then is enough.
- Computers have an order: registration order, except that `use` moves one to the front. Registering
  again keeps the place. While `enforced`, those after the first `max_computers` are **paused**. The
  state is computed from the order and the limit, never stored, so an upgrade undoes it at once.
- A paused computer stays registered and connected, keeps its devices and its place, and works as
  usual on the computer itself. Only phones are refused. Registering one over the limit succeeds and
  it is paused. Nothing is deleted because of a plan.
- `enforced: false`: nothing is ever paused; the limit is only counted.
- Counting: one Analytics Engine data point (dataset `d1v_cloud_computers`) after a registration or a
  removal, and otherwise at most once a day per account, from requests with a user token. Index:
  account id; blobs: plan, `enforced`/`observed`; doubles: computers, limit, computers over the
  limit. No names, no tokens. A missing binding or a failed write changes nothing else.

## 3. Between phone and computer

The `d` strings are JSON objects with a `k`:

| `k` | Direction | Fields |
|---|---|---|
| `hs` | both | `n`: a Noise handshake message |
| `data` | both | `n`: a Noise transport message |
| `error` | computer → phone | `code`: `not_paired`, `bad_handshake`, `busy`, `version`; the connection is closed after |
| `pair_request` | phone → computer | `v`:1, `device_id`, `name`, `platform` (`ios`/`ipados`/`android`), `model`, `commit` |
| `pair_challenge` | computer → phone | `host_key`, `host_nonce` |
| `pair_reveal` | phone → computer | `device_key`, `device_nonce` |
| `pair_result` | computer → phone | `allowed`, `access`, `reason` (`declined`, `expired`) |

### Pairing (once per phone and computer)

1. The phone draws a 32-byte `device_nonce` and sends
   `commit = SHA-256("d1v-commit-v1" ‖ device_key ‖ device_nonce)`.
2. The computer answers with its key and a fresh 32-byte `host_nonce`.
3. The phone checks `host_key` against `host_id`, and reveals. The computer checks the commit and that
   `device_id` matches `device_key`.
4. Both compute the code: `SHA-256("d1v-code-v1" ‖ device_key ‖ host_key ‖ device_nonce ‖ host_nonce)`,
   first 4 bytes big-endian, modulo 1 000 000, six digits with leading zeros, shown as `123 456`.
5. The user compares the two and allows it on the computer, choosing an access level. The phone
   then stores the computer's key and opens a session on the same connection.

A request waits 5 minutes. At most 3 wait at once; a new one from the same device replaces the old.

Test vector: `device_key` = bytes 00…1f, `host_key` = bytes 20…3f, `device_nonce` = 32 × 01,
`host_nonce` = 32 × 02 give commit
`5a9842006a4354c15b1c89d747ba52e018b197eec6c3a3f5ab3d6106b566e631`, code `601963` and
`device_id` `630dcd2966c4336691125448bbb25b4f`. `docs/local-daemon/remote-vectors.json` has these and a
whole Noise session; both implementations test against it.

### Session

`Noise_KK_25519_ChaChaPoly_SHA256`, phone = initiator, prologue
`"d1v-remote-v1|" + host_id + "|" + device_id` (ASCII), empty handshake payloads. The transport
messages carry a byte stream: the daemon's newline-delimited JSON-RPC, cut into plaintexts of at
most 60 000 bytes. The computer gathers what it has to send for up to 50 ms into one message, so
streamed text costs few messages. A message that does not decrypt ends the connection.

## 4. What a device may do

| | `view` | `control` | `full` |
|---|---|---|---|
| Read sessions, tasks, usage, models | yes | yes | yes |
| Send, stop, approve once, new sessions | no | yes | yes |
| Read Only, Ask, Accept Edits | no | yes | yes |
| Full Access mode ("Bypass Permissions"), and sessions already in it | read | read | yes |
| "Always allow" on an approval | no | no | yes |

Every level:

- Allowlist. `view`: `hello`, `remote.self`, `sessions.list`, `sessions.get`, `events.subscribe`,
  `events.list`, `tasks.list`, `tasks.get`, `tasks.tail`, `inbox.list`, `models.list`, `usage.list`.
  `control` and `full` add: `sessions.create`, `sessions.send`, `sessions.interrupt`,
  `sessions.update`, `sessions.archive`, `sessions.compact`, `sessions.side`, `approvals.respond`,
  `inbox.cancel`, `inbox.promote`, `tasks.stop`, `files.search`, `commands.list`,
  `commands.expand`, `sessions.fork`, `account.switch`.
- Pass `{"include_accounts":true}` to `usage.list` for additional Codex and Claude quota rows
  in `account_usage`. The parent row is the active account. To switch, send an existing name,
  e.g. `{"id":"codex","account":"work"}`. This affects the computer and requires an idle agent.
- Fork uses the source session's access rules. Pass `session_id` and optionally `through_seq` for
  a branch ending at one message.
- A folder (`cwd`) must be the `cwd` or `project_root` of a session this computer already has.
- `sessions.send` takes no `attachments` from a remote device yet (phase 2), and a file mention must
  stay inside the session's folder.
- Messages count as `remote_user`; an approval marked `local_only` is refused as before.
- `models.list` answers without `base_url`.
- A session a device wrote to cannot pass its request on to a Full Access session with
  `session_send`, directly or through other sessions, unless it is in Full Access itself.
- Refusals are the RPC error `permission_denied` with a message a person can act on.

Changing the level takes effect on the next call of a live connection; removing a device closes it.

## 5. Daemon methods

All of them on the computer only, except `remote.self`.

- `remote.status` `{}` → `RemoteStatus`:
  ```json
  {"enabled": true, "connection": "online", "problem": null, "name": "Dream's MacBook Pro",
   "paused": false, "plan": "free", "max_computers": 1,
   "host_id": "…", "account_id": "42", "account_label": "me@example.com", "keep_awake": true,
   "devices": [{"device_id": "…", "name": "iPhone", "platform": "ios", "model": "iPhone 17",
                "access": "control", "online": true, "added_at": 0, "last_seen_at": 0}],
   "requests": [{"request_id": "…", "device_id": "…", "name": "iPhone", "platform": "ios",
                 "model": "iPhone 17", "code": "123456", "expires_at": 0}],
   "signed_in": [{"device_id": "…", "name": "iPad", "platform": "ipados", "model": "…", "last_seen_at": 0}]}
  ```
  `connection`: `off`, `connecting`, `online`, `offline` (retrying), `rejected` (the relay no longer
  accepts the host token: turn it off and on). `paused`, `plan` and `max_computers` repeat the relay's
  last `plan` frame; before one arrives, and once it is off, they are `false`, `null`, `null`. `signed_in` lists devices of the account that are
  not in `devices`.
- `remote.enable` `{user_token, account_id, account_label, name}` → `RemoteStatus`. The token is
  used for the one `POST /v1/hosts` and is neither stored nor logged. Another account than before
  forgets the devices of the old one.
- `remote.disable` `{forget?: bool}` → `RemoteStatus`. Closes everything; keeps keys and devices
  unless `forget` (signing out).
- `remote.set` `{keep_awake?, name?}` → `RemoteStatus`.
- `remote.respond` `{request_id, allow, access?}` → `RemoteStatus`. `access` defaults to `control`.
- `remote.update_device` `{device_id, access}` → `RemoteStatus`.
- `remote.remove_device` `{device_id}` → `RemoteStatus`.
- `remote.self` `{}` → `{"access": "control", "name": "Dream's MacBook Pro", "platform": "macos"}`.
- Notification `remote.changed` (params: `RemoteStatus`) to local connections after any change;
  `remote.access_changed` (params as `remote.self`) to a device whose level changed.

State is `<local root>/remote.json`, mode 0600, written to a temporary file and renamed.
`D1V_RELAY_URL` overrides the relay (tests, development).

While it is on and `keep_awake` is set, macOS runs `/usr/bin/caffeinate -s -w <pid of d1vd>`, and on
Windows a thread holds `ES_SYSTEM_REQUIRED` while on mains power: the computer does not fall asleep
on its own. Reconnects back off from 1 s to 60 s with jitter.

## 6. Desktop interface

**Account menu** (macOS direct build; the popover of the sidebar's account row): directly under the
avatar and plan, above the first separator, one row, "Cloud Computer", with a small switch at the end
and a gear button beside it. The switch leaves the menu open. The second line is the state in plain words:

| State | Second line |
|---|---|
| off | Use it from your phone too |
| connecting | Connecting… |
| on, nobody there | Ready for your phone |
| on, devices there | 2 devices connected |
| a phone is asking | "iPhone wants to connect" (accent; click opens the request) |
| offline | No connection, retrying… |
| paused by the plan | Paused by your plan (click opens the settings) |
| signed out | Sign in to use it (switch disabled) |

The row and the gear close the menu and open Settings > Cloud Computer. The first time it is turned on
there, the menu says under the row what to do next: "Open D1V on your iPhone or iPad, sign in with
<account> and choose <this Mac>."

The menu is usually closed, so the avatar in the sidebar carries a dot: green while a device is
connected, accent while one is asking. Nothing for the other states.

**Request**: a sheet over the main window, whatever is on screen; a system notification when the
app is not in front. Device icon, "“iPhone” wants to control this Mac", the code in large digits, "Check
that your iPhone shows the same code", the access level (default Control), Don't Allow / Allow.

**Settings > Cloud Computer** (under "This Mac"): the switch with the state; keep awake; requests;
devices with icon, name, "Connected now" / "Last seen …" and an access menu on each row (View Only,
Control, Full Control, then Remove…); "Signed in, not connected yet" devices; and a footer: sessions stay on
this Mac, the connection is end-to-end encrypted. Full Control is confirmed first: "It can run any
command on this Mac without asking."

**Paused**: a section on top of the settings page, calm, not red: "This Mac is paused", "Your Free plan
covers 1 cloud computer, and another one is using it. Devices and permissions are kept.", then
"Upgrade Plan" and "Use This Mac Instead". Opening the page and coming back from a purchase ask the relay for
the list, which refreshes the limit. Permissions, removing devices and approvals are never tied to a plan.

## 7. Phone interface

A "Computers" tab (iPhone) or sidebar row (iPad).

1. **Computers**: name, online dot, "Allowed / Needs approval". Empty: how to turn it on on the Mac.
   A paused computer says "Paused by your plan"; tapping it offers "Use This Computer Instead" and
   "Upgrade Plan". While the limit is enforced the footer says how many computers the plan covers.
2. **Waiting**: the code in large digits, "On <Mac>, check the code and click Allow."
3. **Sessions** of that computer by project, newest first, with a state symbol, and those waiting for
   an answer first. A New Session button.
4. **Conversation**: Markdown, grouped steps, live text, approvals as cards with Allow / Don't Allow at
   the bottom, stop button. The composer has the model and permission menus of the desktop.
5. **New Session**: project (from that computer's), model, permission mode, first message.

Choosing Full Access asks for Face ID / Touch ID / passcode each time. What the level does not allow
is shown disabled with the reason, not hidden. A lost connection shows a bar and retries; text
in the composer is kept.
