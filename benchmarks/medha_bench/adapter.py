"""Installed-agent adapter for the real Medha binary (Harbor 0.25.0)."""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import shlex
import tempfile
import subprocess
import time
from pathlib import Path

os.environ.setdefault("LITELLM_LOCAL_MODEL_COST_MAP", "True")

from harbor.agents.agent_auth_resolution import ModelConnectionSpec, ProviderAccess
from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.models.agent.context import AgentContext
from harbor.models.model_api_format import ModelApiFormat

from . import trajectory


class MedhaAgent(BaseInstalledAgent):
    capabilities = AgentCapabilities(base_url=True, reasoning_effort=True)
    MODEL_CONNECTION = ModelConnectionSpec(
        default_provider="openai",
        agent_provider_access=ProviderAccess(
            api_key_candidate_names=["MEDHA_API_KEY"],
            base_url_candidate_names=["MEDHA_BASE_URL"],
        ),
        supported_api_formats=[ModelApiFormat.OPENAI_CHAT_COMPLETIONS,
                               ModelApiFormat.OPENAI_RESPONSES,
                               ModelApiFormat.ANTHROPIC_MESSAGES],
        api_key_destination_names={"default": "MEDHA_API_KEY"},
        base_url_destination_names={"default": "MEDHA_BASE_URL"},
        inject_default_base_url=True,
        default_api_format_by_provider={"openai": ModelApiFormat.OPENAI_RESPONSES,
                                        "anthropic": ModelApiFormat.ANTHROPIC_MESSAGES,
                                        "default": ModelApiFormat.OPENAI_CHAT_COMPLETIONS},
    )

    def __init__(self, *args, binary: str, protocol: str = "open-ai-responses",
                 max_context_tokens: int | None = None, max_output_tokens: int | None = None,
                 reasoning_effort: str = "high",
                 max_turns: int | None = None, max_tokens: int | None = None,
                 wall_seconds: int | None = None, commit_changes: bool = False,
                 binary_sha256: str | None = None, auth_helper: str | None = None,
                 profile_sha256: str | None = None, approval_mode: str = "benchmark",
                 tools_preset: str = "full", autonomy: str = "normal",
                 binary_volume: str | None = None, **kwargs):
        self.binary = Path(binary).expanduser().resolve()
        self.protocol = protocol
        self.max_context_tokens = max_context_tokens
        self.max_output_tokens = max_output_tokens
        self.reasoning_effort = reasoning_effort
        self.max_turns = max_turns
        self.max_tokens = max_tokens
        self.wall_seconds = wall_seconds
        self.commit_changes = commit_changes
        self.binary_sha256 = binary_sha256
        self.auth_helper = auth_helper
        self.profile_sha256 = profile_sha256
        if approval_mode not in {"benchmark", "deny"}:
            raise ValueError("approval_mode must be benchmark or deny")
        self.approval_mode = approval_mode
        if tools_preset not in ("minimal", "full"):
            raise ValueError("tools_preset must be minimal or full")
        self.tools_preset = tools_preset
        self.autonomy = autonomy
        self.binary_volume = binary_volume
        super().__init__(*args, **kwargs)

    @staticmethod
    def name() -> str:
        return "medha"

    def get_version_command(self) -> str:
        return "/installed-agent/medha-bench/medha --version"

    async def install(self, environment) -> None:
        digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        if self.binary_sha256 and digest != self.binary_sha256:
            raise ValueError("Medha binary changed after planning; regenerate the benchmark plan")
        self.binary_sha256 = digest
        seconds = {}
        clock = time.monotonic()

        def lap(step: str) -> None:
            nonlocal clock
            now = time.monotonic()
            seconds[step] = round(now - clock, 3)
            clock = now

        root = "/installed-agent/medha-bench"
        await self.exec_as_root(environment, f"mkdir -p {root}/medha_bench")
        binary_from = "upload"
        if self.binary_volume:
            # Used only when its checksum is this build's; otherwise the binary is uploaded.
            source = shlex.quote(f"{self.binary_volume}/{digest}/medha")
            try:
                copied = await self.exec_as_root(
                    environment, f"src={source}; if [ -f $src ]; then cp $src {root}/medha && "
                                 f"sha256sum {root}/medha; fi", timeout_sec=120)
            except RuntimeError:
                copied = None
            if copied and (copied.stdout or "").split()[:1] == [digest]:
                binary_from = "volume"
        if binary_from == "upload":
            await environment.upload_file(self.binary, f"{root}/medha")
        lap("binary")
        await self.ensure_system_dependencies(environment, ("python3",))
        lap("python")
        package = Path(__file__).parent
        for name in ("__init__.py", "meter.py", "run_agent.py", "acp_driver.py"):
            await environment.upload_file(package / name, f"{root}/medha_bench/{name}")
        await self.exec_as_root(environment, f"chmod -R a+rX {root} && chmod a+x {root}/medha")
        await self.exec_as_agent(environment, "python3 -c 'import sqlite3, ssl'", timeout_sec=30)
        lap("files")
        await self._check_version(environment)
        lap("version")
        (Path(self.logs_dir) / "setup-timings.json").write_text(
            json.dumps({"binary_from": binary_from, "seconds": seconds}) + "\n")

    async def _check_version(self, environment) -> None:
        version_command = self.get_version_command()
        version = await environment.exec(command=version_command, timeout_sec=30)
        if version.return_code != 0:
            output = f"{version.stdout or ''}\n{version.stderr or ''}"
            if "libdbus-1.so.3" in output:
                await self.exec_as_root(
                    environment, "apt-get update && apt-get install -y --no-install-recommends libdbus-1-3",
                    env={"DEBIAN_FRONTEND": "noninteractive"},
                )
            await self.exec_as_agent(environment, version_command, timeout_sec=30)

    async def _upload_seed(self, environment, destination: str, directory: Path) -> None:
        await self.exec_as_root(environment, f"mkdir -p {destination} && chmod 700 {destination}")
        for path in directory.iterdir():
            await environment.upload_file(path, f"{destination}/{path.name}")
        owner = shlex.quote(str(environment.default_user or "root"))
        await self.exec_as_root(environment, f"chown -R {owner} {destination} && "
                                 f"chmod 600 {destination}/*")

    @with_prompt_template
    async def run(self, instruction: str, environment, context: AgentContext) -> None:
        root = "/installed-agent/medha-bench"
        logs = str(self.environment_logs_dir)
        with tempfile.TemporaryDirectory(prefix="medha-bench-prompt-") as directory:
            prompt = Path(directory) / "instruction.txt"
            prompt.write_text(instruction)
            await environment.upload_file(prompt, f"{root}/instruction.txt")
        if self.auth_helper:
            with tempfile.TemporaryDirectory(prefix="medha-bench-auth-") as directory:
                selected = json.loads(subprocess.check_output(
                    [self.auth_helper, "snapshot", directory], text=True))
                if selected["profile_sha256"] != self.profile_sha256:
                    raise ValueError("Medha's default model changed since planning; create a new plan")
                await self._upload_seed(environment, f"{root}/seed", Path(directory))
        connection = self.model_connection
        env = {} if self.auth_helper else dict(connection.env)
        credential = env.pop("MEDHA_API_KEY", None)
        if credential:
            # Docker exec includes environment values in the command reported on errors.
            with tempfile.TemporaryDirectory(prefix="medha-bench-auth-") as directory:
                seed = Path(directory) / "env.json"
                seed.write_text(json.dumps({"MEDHA_API_KEY": credential}))
                await self._upload_seed(environment, f"{root}/seed", seed.parent)
        env["MEDHA_MODEL"] = connection.model_id or self.model_name.split("/", 1)[-1]
        endpoint = connection.execution_base_url or connection.inference_base_url
        if self.auth_helper:
            env["MEDHA_MODEL"] = selected["model_id"]
            endpoint = selected["base_url"]
        if not endpoint:
            raise ValueError("Set the benchmark model.base_url to the exact inference endpoint")
        env.update(MEDHA_BASE_URL=endpoint, MEDHA_PROTOCOL=self.protocol,
                   MEDHA_REASONING_EFFORT=self.reasoning_effort,
                   MEDHA_TOOLS=self.tools_preset, MEDHA_MODE=self.autonomy, PYTHONPATH=root)
        if self.max_turns is not None:
            env["MEDHA_MAX_TURNS"] = str(self.max_turns)
        if self.max_tokens is not None:
            env["MEDHA_MAX_TOKENS"] = str(self.max_tokens)
        if not self.auth_helper:
            env["MEDHA_AUTH"] = "x-api-key" if self.protocol == "anthropic" else "bearer"
        if self.max_context_tokens is not None:
            env["MEDHA_MAX_CTX"] = str(self.max_context_tokens)
        if self.max_output_tokens is not None:
            env["MEDHA_MAX_OUTPUT_TOKENS"] = str(self.max_output_tokens)
            env["BENCH_METER_MAX_OUTPUT"] = str(self.max_output_tokens)
        command = (f"python3 -m medha_bench.run_agent --binary {root}/medha "
                   f"--logs-dir {shlex.quote(logs)} --instruction-file {root}/instruction.txt "
                   f"--approval-mode {self.approval_mode}")
        if self.wall_seconds is not None:
            env["MEDHA_MAX_WALL"] = str(self.wall_seconds)
            command += f" --wall-seconds {self.wall_seconds}"
        if self.auth_helper or credential:
            command += f" --auth-seed {root}/seed"
        if self.commit_changes:
            command += " --commit"
        try:
            await self.exec_as_agent(environment, command, env=env)
        except asyncio.CancelledError:
            pid_file = shlex.quote(f"{logs}/.medha-launcher.pid")
            try:
                await environment.exec(
                    command=f"if [ -s {pid_file} ]; then "
                            f'pid=$(cat {pid_file}); kill -TERM "$pid" 2>/dev/null || exit 0; '
                            f'while [ -e {pid_file} ] && kill -0 "$pid" 2>/dev/null; do sleep 0.1; done; fi',
                    timeout_sec=15,
                )
            except Exception:
                self.logger.warning("Could not confirm the benchmark launcher stopped after cancellation")
            raise
        finally:
            # Preserve metadata even when the CLI exits nonzero or reaches its budget.
            try:
                await environment.download_file(f"{logs}/metrics.json", self.logs_dir / "metrics.json")
            except Exception:
                pass  # missing metrics remain unknown; runner retains the original failure
            if not (self.logs_dir / "events.jsonl").is_file():
                try:
                    await environment.download_file(f"{logs}/events.jsonl", self.logs_dir / "events.jsonl")
                except Exception:
                    pass  # no event log means no trajectory, not a failed trial
            self.populate_context_post_run(context)
            try:
                trajectory.write(self.logs_dir, agent_version=self.version() or "unknown",
                                 reasoning_effort=self.reasoning_effort)
            except Exception as error:
                self.logger.warning("Could not write the Harbor trajectory: %s", error)

    def populate_context_post_run(self, context: AgentContext) -> None:
        path = self.logs_dir / "metrics.json"
        if not path.is_file():
            return
        metrics = json.loads(path.read_text())
        usage = metrics["usage"]
        context.n_input_tokens = usage["input_tokens"]
        context.n_output_tokens = usage["output_tokens"]
        context.n_cache_tokens = usage["cached_input_tokens"]
        context.metadata = {**(context.metadata or {}), "medha_bench": metrics,
                            "binary_sha256": self.binary_sha256}
