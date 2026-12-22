"""Harbor agent that runs a task through d1vd, the D1V local daemon.

    harbor run -d terminal-bench@2.0 --agent d1vd_agent:D1vd -m <model> ...

Needs, on the host:
- D1V_TB_BIN: a folder holding Linux builds of `d1vd` and `d1v-run` for the task images'
  architecture (see bench/tbench/README.md for the build).
- D1V_TB_KEY: the model API key. D1V_TB_URL: an OpenAI Chat Completions base URL
  (default https://pai.d1v.ai/v1).

setup() copies both binaries into the container and writes a providers.json with the key
(mode 0600, inside the container only). run() starts the daemon, sends the instruction as
one turn with the full_access preset, waits for the turn to end and saves every session
event to the trial's agent log folder.
"""

from __future__ import annotations

import json
import os
import shlex
import tempfile
from pathlib import Path

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

REMOTE = "/opt/d1v"
HOME = "/tmp/d1v-home"
PROVIDER = "bench"


class D1vd(BaseAgent):
    @staticmethod
    def name() -> str:
        return "d1vd"

    def version(self) -> str | None:
        return os.environ.get("D1V_TB_VERSION", "0.1.55")

    def _model(self) -> str:
        name = self.model_name or ""
        # Harbor passes "provider/model"; PAI model ids may themselves contain a slash.
        return name.split("/", 1)[1] if name.startswith("pai/") else name

    async def setup(self, environment: BaseEnvironment) -> None:
        configured_bin = os.environ.get("D1V_TB_BIN", "")
        bin_dir = Path(configured_bin)
        if not configured_bin or not bin_dir.is_dir():
            raise RuntimeError("D1V_TB_BIN must point to a directory containing d1vd and d1v-run")
        key = os.environ.get("D1V_TB_KEY", "")
        if not key:
            raise RuntimeError("D1V_TB_KEY is required")
        model = self._model()
        if not model:
            raise RuntimeError("a model must be selected for the d1vd agent")

        for name in ("d1vd", "d1v-run"):
            binary = bin_dir / name
            if not binary.is_file() or not os.access(binary, os.X_OK):
                raise RuntimeError(f"missing executable benchmark binary: {binary}")

        await environment.exec(f"mkdir -p {REMOTE} {HOME}", user="root")
        for name in ("d1vd", "d1v-run"):
            await environment.upload_file(bin_dir / name, f"{REMOTE}/{name}")
        await environment.exec(f"chmod 755 {REMOTE}/d1vd {REMOTE}/d1v-run", user="root")

        providers = {"default": PROVIDER, "profiles": [{
            "id": PROVIDER, "name": "Bench",
            "base_url": os.environ.get("D1V_TB_URL", "https://pai.d1v.ai/v1"),
            "api_key": key, "protocol": "chat", "models": [model]}]}
        with tempfile.TemporaryDirectory() as scratch:
            local = Path(scratch) / "providers.json"
            local.write_text(json.dumps(providers))
            local.chmod(0o600)
            await environment.exec(f"mkdir -p {HOME}/d1v-local")
            await environment.upload_file(local, f"{HOME}/d1v-local/providers.json")
        await environment.exec(f"chmod 600 {HOME}/d1v-local/providers.json")

    async def run(self, instruction: str, environment: BaseEnvironment,
                  context: AgentContext) -> None:
        model = shlex.quote(self._model())
        with tempfile.TemporaryDirectory() as scratch:
            prompt = Path(scratch) / "prompt.md"
            prompt.write_text(instruction)
            await environment.upload_file(prompt, f"{HOME}/prompt.md")

        log_dir = str(self.environment_logs_dir)
        quoted_log_dir = shlex.quote(log_dir)
        env = (f"HOME={HOME} D1V_LOCAL_HOME={HOME}/d1v-local "
               f"D1V_LOCAL_MODEL={model} RUST_LOG=warn")
        script = f"""
set -u
mkdir -p {quoted_log_dir}
cwd="$(pwd)"
export {env}
socket="$({REMOTE}/d1vd --print-endpoint)"
{REMOTE}/d1vd > {quoted_log_dir}/d1vd.log 2>&1 &
daemon=$!
{REMOTE}/d1v-run --socket "$socket" --cwd "$cwd" --provider {PROVIDER} \\
  --model {model} --prompt-file {HOME}/prompt.md \\
  > {quoted_log_dir}/events.jsonl 2> {quoted_log_dir}/d1v-run.log
status=$?
kill -TERM $daemon 2>/dev/null
wait $daemon 2>/dev/null
exit $status
"""
        result = await environment.exec(f"bash -c {shlex.quote(script)}")
        context.metadata = {**(context.metadata or {}), "exit_code": result.return_code}
        try:
            await environment.download_dir(log_dir, self.logs_dir)
        except Exception as error:  # noqa: BLE001 - logs are best effort
            self.logger.warning("could not download d1vd logs: %s", error)
        self._count_usage(context)

    def _count_usage(self, context: AgentContext) -> None:
        """Sum token usage from the saved events, when the daemon reported it."""
        events = Path(self.logs_dir) / "events.jsonl"
        if not events.exists():
            return
        prompt_tokens = completion_tokens = tool_calls = 0
        for line in events.read_text(errors="replace").splitlines():
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            if event.get("type") == "tool_call":
                tool_calls += 1
            usage = event.get("usage") or {}
            prompt_tokens += int(usage.get("input_tokens") or usage.get("prompt_tokens") or 0)
            completion_tokens += int(usage.get("output_tokens")
                                     or usage.get("completion_tokens") or 0)
        context.n_input_tokens = prompt_tokens or None
        context.n_output_tokens = completion_tokens or None
        context.metadata = {**(context.metadata or {}), "tool_calls": tool_calls}
