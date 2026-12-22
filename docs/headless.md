# Headless mode: `d1v agent run`

Runs one prompt with the local coding agent, prints the answer and exits. For scripts, CI
jobs and pipes.

```bash
d1v agent run -p "What does this repository do?"
git diff | d1v agent run -p "Review this change"
d1v agent run -p "Fix the failing test" --permission-mode full-access --max-time 15m
```

The command is a client of the local daemon (`d1vd`). It uses the daemon that is running,
such as the one of the D1V app, or starts one (`d1v daemon run`) that keeps running
afterwards; its log is `logs/d1vd.log` in the daemon's data directory. The run is an
ordinary session: it shows in the app and can be continued there. No D1V login is needed;
the model comes from the daemon's configuration (below).

## Options

| Option | Meaning |
| --- | --- |
| `-p`, `--prompt <TEXT>` | The prompt. `-p -`, or no `-p` with piped input, reads it from stdin. With both a prompt and piped input, the input is added after the prompt as context, marked as not being instructions. At most 10 MiB. |
| `--format text\|json\|stream-json` | Output, see below. Also `D1V_FORMAT`. |
| `--cwd <DIR>` | Directory the agent works in. Default: the current one. |
| `--provider <ID>`, `--model <ID>` | A provider profile (or `agent:<name>` for an installed coding agent) and a model id, as in the app's model menu. |
| `--permission-mode <MODE>` | What the agent may do without asking, see below. Default: `ask`. |
| `--resume <SESSION>` | Continue a session by id. |
| `--continue` | Continue the most recently used session of the directory. |
| `--max-time <DURATION>` | Interrupt the turn after `90s`, `10m`, `1h`. |
| `--bare` | Ignore the project's own configuration, see below. |

With `--resume` and `--continue`, `--provider`, `--model` and `--permission-mode` change the
session's own settings, as choosing them in the app does. A session that is in the middle
of a turn is refused rather than queued behind it.

There is no option for a number of turns: the daemon has one step limit for all sessions
(200 steps per turn), which ends a run with the status `step_limit`.

If stdin is a pipe that nobody closes, the command waits for it. Redirect it from
`/dev/null` when a script has nothing to pipe.

## Permissions

Nobody is present to approve anything, so whatever the mode would ask about is **denied**.
The model is told that nobody could be asked and may go on without the action. The denial
is printed on stderr, listed in `approvals_denied`, logged in the session, and makes the
exit code 5 even if the turn completed.

| Mode | Runs without asking |
| --- | --- |
| `read-only` | Reading files in the directory. |
| `ask` (default) | The same, plus what "always allow" grants you gave earlier for this directory cover. |
| `accept-edits` | Also creating and changing files inside the directory. |
| `full-access` | Also shell commands and everything else, except a few dangerous actions, which are still denied. |

A server in the project's `.mcp.json` that you have not approved also counts as a denied
action, in every mode except `read-only`: the run goes on without it and exits with 5.
Approve it first with `d1v agent mcp approve`, or use `--bare`.

Use `full-access` only where the machine itself is disposable, such as a CI container.

A session left in `accept-edits` or `full-access` is not resumed in that mode silently:
the run must name its mode with `--permission-mode`, or it ends with a usage error.

## `--bare`

A bare session does not read:

- instruction files (`AGENTS.md`, `CLAUDE.md`, `.d1v/AGENTS.md`);
- the model key and endpoint in the project's `.env`; the model comes from `--provider`,
  the default provider profile or the account's default project;
- project settings and project MCP servers.

Use it when the result must not depend on what the checkout contains, for example on a pull
request from a fork. The agent can still open these files as ordinary files. The setting
belongs to the session and stays when it is resumed, so it is only accepted for new ones.

## Output

`text` prints only the final answer on stdout. Progress, denials and errors go to stderr. A
run without a final answer (failed, interrupted) prints nothing on stdout.

`json` prints one object on stdout when the run ends, whatever the outcome. `stream-json`
prints one JSON object per line as things happen, and the same object as the last line.
Only a command line that cannot be parsed (an unknown option or value) prints no object: its
error is JSON on stderr. New fields and event types may be added; ignore what you do not
know.

### The result object

| Field | Type | Meaning |
| --- | --- | --- |
| `type` | string | `result` |
| `status` | string | See the exit codes. |
| `exit_code` | number | The exit code of the command. |
| `session_id` | string or null | For `--resume`. Null when no session was reached. |
| `turn_id` | string or null | The last turn of the run. |
| `result` | string or null | The final answer. |
| `error` | string or null | Why the status is not `completed`. |
| `question` | string or null | What the agent asked, with the status `input_required`. |
| `usage` | object | `input_tokens`, `output_tokens`, `cached_tokens` of the main agent in this run. Subagents are not counted, and providers that report no usage (`agent:<name>`) give 0. |
| `duration_ms` | number | Wall-clock time of the command. |
| `cwd`, `model`, `provider` | string or null | `model` and `provider` are null when the daemon's default is used. |
| `permission_mode` | string or null | `read_only`, `ask`, `accept_edits` or `full_access`. |
| `bare` | boolean | |
| `approvals_denied` | array | `approval_id`, `tool`, `summary`, `subject` (the path or command), `decision`, `agent_path`. |
| `background_tasks` | array | `id`, `kind`, `title` of commands the session leaves running, such as a development server. They are not stopped; see `d1v daemon tasks`. |

### `stream-json`

1. `{"type":"session", ...}` with `session_id`, `resumed`, `cwd`, `model`, `provider`,
   `permission_mode`, `bare` and `daemon_version`.
2. The session's events from the prompt on, as the daemon logs them. Each has `type`,
   `session_id`, `seq`, `at` (milliseconds) and `agent_path` (`["main"]`, or
   `["main","explore#1"]` for a subagent). The types are `message`, `turn_started`,
   `assistant_text`, `reasoning`, `tool_call`, `tool_started`, `tool_result`,
   `approval_requested`, `approval_resolved`, `todo`, `task_note`, `compacted`, `error` and
   `turn_finished`. Text arrives per step, not per token.
3. The result object.

The run ends when the agent's turn ends. If the agent started subagents, their results
start further turns, and the run includes them. It does not wait for background commands.

When the reader closes stdout (`| head -1`), the turn is interrupted and the command ends
without a message.

## Exit codes

| Code | `status` | Meaning |
| --- | --- | --- |
| 0 | `completed` | The turn completed and nothing was denied. |
| 1 | `failed` | The turn failed (a model error, no model configured) or could not start. |
| 1 | `step_limit` | The turn reached the daemon's step limit; `result` is a summary. |
| 1 | `input_required` | The agent ended with a question. Answer it with `--resume`. |
| 2 | `usage_error` | Wrong options, no prompt, or an unknown session or directory. |
| 5 | `approval_denied` | At least one action needed approval and was denied. |
| 6 | `daemon_unavailable` | The daemon could not be started, is too old, or was lost. |
| 7 | `time_limit` | `--max-time` was reached and the turn was interrupted. |
| 130 | `interrupted` | Ctrl-C, SIGTERM or a closed terminal, or another client stopped the turn. |

Ctrl-C interrupts the turn in the daemon and stops the subagents the run started, then
reports. A second Ctrl-C exits at once. Files changed before the interruption stay changed.
A command killed with SIGKILL cannot interrupt anything: the turn goes on in the daemon,
where approvals are still denied while no client is connected.

## CI example

GitHub Actions, reviewing a pull request without letting its content configure the agent.
The provider profile names the environment variable that holds the key, so the key itself is
in no file. The daemon must be started with that variable set, which the first
`d1v agent run` of the job does.

```yaml
name: Review
on: pull_request
permissions:
  contents: read
jobs:
  review:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - run: cargo install d1v-cli --locked
      - name: Configure the model
        run: |
          mkdir -p ~/.d1v/local
          cat > ~/.d1v/local/providers.json <<'JSON'
          {"default": "ci", "profiles": [{
            "id": "ci", "name": "CI", "protocol": "chat",
            "base_url": "https://llm.example.com/v1",
            "api_key_env": "MODEL_API_KEY", "models": ["your-model"]}]}
          JSON
      - name: Review
        env:
          MODEL_API_KEY: ${{ secrets.MODEL_API_KEY }}
        run: |
          code=0
          git diff "origin/$GITHUB_BASE_REF...HEAD" |
            d1v agent run --bare --permission-mode read-only --max-time 10m \
              --format json -p "Review this diff. List real bugs only." > review.json || code=$?
          jq -r '.result // .error' review.json >> "$GITHUB_STEP_SUMMARY"
          # 5: the agent wanted to do more than read, and was not allowed to.
          [ "$code" -eq 0 ] || [ "$code" -eq 5 ]
```

GitHub does not pass secrets to workflows of pull requests from forks, so this job fails
for them. Do not work around that with `pull_request_target`: commands run by the agent can
read the daemon's environment.
