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
`GET {BACKEND_URL}/api/user/info` (`Authorization: Bearer`) and takes the user's `id` as
`account_id`. The answer is an envelope `{code, message, data}` whose `data.id` is the id; a non-200
status or `code` other than 0/200 is a refusal. Positive answers are cached in the isolate for 60 s
under the token's SHA-256. Tokens are never logged and never accepted in a query string.

A **host token** is `hst_<account_id>_<host_id>_<43 base64url chars>`. The object stores only its
SHA-256. It can do one thing: connect as that computer (and withdraw it).

| Call | Auth | Meaning |
|---|---|---|
| `GET /health` | none | `{"ok":true}` |
| `POST /v1/hosts` `{host_id, name, platform, public_key}` | user | Registers the computer (again: replaces its token). → `{host_token, account_id}` |
| `GET /v1/hosts` | user | `{hosts:[{host_id, name, platform, public_key, online, last_seen_at}]}` |
| `DELETE /v1/hosts/{host_id}` | user or that host's token | Forgets it and closes its connections |
| `PUT /v1/devices/{device_id}` `{name, platform, model}` | user | A phone says it is signed in. → `{}` |
| `DELETE /v1/devices/{device_id}` | user | Signed out |
| `GET /v1/host` (WebSocket) | host token | The computer's connection. A newer one replaces the older (close 4409) |
| `GET /v1/client?host_id=&device_id=` (WebSocket) | user | A phone's connection to one computer. 404 `unknown_host`, 503 `host_offline` before the upgrade |

Errors: `{"error": "<code>", "message": "<English>"}` with codes `unauthorized` 401, `bad_request`
400, `unknown_host` 404, `host_offline` 503, `too_many` 429, `backend_unavailable` 502.
Limits: 16 hosts and 32 devices per account, 16 client connections per host, names cut to 80
characters, WebSocket messages up to 128 KiB (larger: close 1009). `last_seen_at` is Unix ms.

**Computer side**, JSON text frames:

- relay → host: `{"t":"open","c":"<conn>","device_id":"…"}`, `{"t":"msg","c":"…","d":"<string>"}`,
  `{"t":"close","c":"…"}`, `{"t":"devices","devices":[{device_id,name,platform,model,last_seen_at}]}`
  (on connecting and after every change).
- host → relay: `{"t":"msg","c":"…","d":"<string>"}`, `{"t":"close","c":"…"}`.

**Phone side**: every text frame is the `d` string itself, both ways. When the computer goes away
its phones are closed with 4410; a phone closed by the computer gets 4403.

Keep-alive: both sides send the text frame `ping` every 25 s; the object answers `pong` through
`setWebSocketAutoResponse`, so it is not woken. Neither is forwarded.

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
  `commands.expand`.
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
   "host_id": "…", "account_id": "42", "account_label": "me@example.com", "keep_awake": true,
   "devices": [{"device_id": "…", "name": "iPhone", "platform": "ios", "model": "iPhone 17",
                "access": "control", "online": true, "added_at": 0, "last_seen_at": 0}],
   "requests": [{"request_id": "…", "device_id": "…", "name": "iPhone", "platform": "ios",
                 "model": "iPhone 17", "code": "123456", "expires_at": 0}],
   "signed_in": [{"device_id": "…", "name": "iPad", "platform": "ipados", "model": "…", "last_seen_at": 0}]}
  ```
  `connection`: `off`, `connecting`, `online`, `offline` (retrying), `rejected` (the relay no longer
  accepts the host token: turn it off and on). `signed_in` lists devices of the account that are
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

While it is on and `keep_awake` is set, macOS runs `/usr/bin/caffeinate -s -w <pid of d1vd>`: the
Mac does not fall asleep on mains power. Reconnects back off from 1 s to 60 s with jitter.

## 6. Desktop interface

**Sidebar, above the account row** (macOS direct build): one row, "Cloud Computer", with a small
switch at the end and a gear button beside it. The second line is the state in plain words:

| State | Second line |
|---|---|
| off | Use it from your phone too |
| connecting | Connecting… |
| on, nobody there | Ready for your phone |
| on, devices there | 2 devices connected |
| a phone is asking | "iPhone wants to connect" (accent; click opens the request) |
| offline | No connection, retrying… |
| signed out | Sign in to use it (switch disabled) |

The gear opens Settings > Cloud Computer. The first time it is turned on, a popover from the row says what to
do next: "Open D1V on your iPhone or iPad, sign in with <account> and choose <this Mac>."

**Request**: a sheet over the main window, whatever is on screen; a system notification when the
app is not in front. Device icon, "“iPhone” wants to control this Mac", the code in large digits, "Check
that your iPhone shows the same code", the access level (default Control), Don't Allow / Allow.

**Settings > Cloud Computer** (under "This Mac"): the switch with the state; keep awake; requests;
devices with icon, name, "Connected now" / "Last seen …" and an access menu on each row (View Only,
Control, Full Control, then Remove…); "Signed in, not connected yet" devices; and a footer: sessions stay on
this Mac, the connection is end-to-end encrypted. Full Control is confirmed first: "It can run any
command on this Mac without asking."

## 7. Phone interface

A "Computers" tab (iPhone) or sidebar row (iPad).

1. **Computers**: name, online dot, "Allowed / Needs approval". Empty: how to turn it on on the Mac.
2. **Waiting**: the code in large digits, "On <Mac>, check the code and click Allow."
3. **Sessions** of that computer by project, newest first, with a state symbol, and those waiting for
   an answer first. A New Session button.
4. **Conversation**: Markdown, grouped steps, live text, approvals as cards with Allow / Don't Allow at
   the bottom, stop button. The composer has the model and permission menus of the desktop.
5. **New Session**: project (from that computer's), model, permission mode, first message.

Choosing Full Access asks for Face ID / Touch ID / passcode each time. What the level does not allow
is shown disabled with the reason, not hidden. A lost connection shows a bar and retries; text
in the composer is kept.
