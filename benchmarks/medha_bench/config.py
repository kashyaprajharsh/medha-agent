"""Resolve a versioned experiment into Harbor's actual JobConfig schema."""

from __future__ import annotations

import copy
import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib
import uuid
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
IMPORT_PATH = "medha_bench.adapter:MedhaAgent"
VOLUME_MOUNT = "/medha-bench"
AUTONOMY_MODES = ("careful", "normal", "autopilot")


def read_profile(path: Path, *, resolve_default: bool = True) -> dict:
    with path.open("rb") as stream:
        data = tomllib.load(stream)
    allowed = {"schema_version", "model", "run", "medha", "suites", "suites_file"}
    if data.get("schema_version") != 1 or set(data) - allowed:
        raise ValueError("Expected schema_version = 1 and only documented profile sections")
    for section in ("model", "run", "medha"):
        if not isinstance(data.get(section), dict):
            raise ValueError(f"Missing [{section}] configuration")
    if "suites_file" in data:
        suites_file = data.pop("suites_file")
        if not isinstance(suites_file, str) or not suites_file:
            raise ValueError("suites_file must name a TOML file")
        with (path.parent / suites_file).open("rb") as stream:
            catalog = tomllib.load(stream)
        if set(catalog) != {"suites"} or not isinstance(catalog["suites"], dict):
            raise ValueError("The suites file must contain a [suites] table")
        inline_suites = data.get("suites", {})
        if not isinstance(inline_suites, dict):
            raise ValueError("Expected a [suites] table in the profile")
        data["suites"] = {**catalog["suites"], **inline_suites}
    if not isinstance(data.get("suites"), dict) or not data["suites"]:
        raise ValueError("Configure suites inline or use suites_file")
    model = data["model"]
    if model.get("source") == "medha-default" and not resolve_default:
        return data
    if model.get("source") == "medha-default":
        helper = (ROOT / data["medha"]["auth_helper"]).resolve()
        if not helper.is_file():
            raise ValueError("Build the host configuration helper first: medha-bench build-auth")
        selected = json.loads(subprocess.check_output([str(helper), "describe"], text=True))
        api_format = {"open-ai-chat": "openai_chat_completions",
                      "open-ai-responses": "openai_responses",
                      "anthropic": "anthropic_messages"}.get(selected["protocol"])
        if api_format is None:
            raise ValueError(f"Benchmark adapter does not implement protocol {selected['protocol']!r}")
        provider = selected.get("provider_id") or (
            "anthropic" if api_format == "anthropic_messages" else "openai")
        model.update(name=f"{provider}/{selected['model_id']}", base_url=selected["base_url"],
                     api_key_env="MEDHA_API_KEY", api_format=api_format,
                     auth=selected["auth"], selected=selected)
        if selected.get("max_context_tokens"):
            model["max_context_tokens"] = selected["max_context_tokens"]
    if not model.get("name") or "/" not in model["name"]:
        raise ValueError("model.name must include the exact provider/model identifier")
    if not re.fullmatch(r"[A-Z][A-Z0-9_]*", model.get("api_key_env", "")):
        raise ValueError("model.api_key_env must name an environment variable, not contain a key")
    if set(model) - {"name", "base_url", "api_key_env", "api_format", "effort",
                     "max_context_tokens", "max_output_tokens", "source", "selected", "auth"}:
        raise ValueError("Unknown model setting; secrets belong in environment variables")
    if not model.get("base_url", "").startswith(("https://", "http://")):
        raise ValueError("Set model.base_url to the exact inference endpoint")
    if model.get("max_context_tokens") is not None and model["max_context_tokens"] <= 0:
        raise ValueError("Omit unknown context length; a configured length must be positive")
    if model.get("max_output_tokens") is not None and model["max_output_tokens"] <= 0:
        raise ValueError("Omit an unknown longest reply; a configured one must be positive")
    if not 1 <= data["run"].get("attempts", 1) <= 100:
        raise ValueError("run.attempts must be between 1 and 100")
    return data


def linux_binary(path: Path) -> dict:
    with path.open("rb") as stream:
        header = stream.read(20)
    if len(header) != 20 or header[:4] != b"\x7fELF" or header[4:6] != b"\x02\x01":
        raise ValueError(f"Expected a 64-bit little-endian Linux ELF binary: {path}")
    architecture = {62: "amd64", 183: "arm64"}.get(int.from_bytes(header[18:20], "little"))
    if architecture is None:
        raise ValueError("Only Linux amd64 and arm64 binaries are supported")
    return {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            "architecture": architecture}


def git_revision(path: Path) -> str:
    return subprocess.check_output(["git", "-C", str(path), "rev-parse", "HEAD"],
                                   text=True, stderr=subprocess.DEVNULL).strip()


def make_plan(profile: dict, suite_name: str, *,
              attempts: int | None = None, max_tasks: int | None = None,
              run_name: str | None = None) -> tuple[dict, dict]:
    data = copy.deepcopy(profile)
    suite = data["suites"].get(suite_name)
    if not suite:
        raise ValueError(f"Unknown suite {suite_name!r}; choose {', '.join(data['suites'])}")
    count = attempts if attempts is not None else data["run"].get("attempts", 1)
    if not 1 <= count <= 100 or (max_tasks is not None and max_tasks < 1):
        raise ValueError("attempts must be between 1 and 100 and max-tasks must be positive")
    model, run, medha = data["model"], data["run"], data["medha"]
    tools_preset = medha.get("tools_preset", "full")
    if tools_preset not in ("minimal", "full"):
        raise ValueError("medha.tools_preset must be minimal or full")
    autonomy = medha.get("autonomy", "normal")
    if autonomy not in AUTONOMY_MODES:
        raise ValueError("medha.autonomy must be careful, normal, or autopilot")
    timestamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    job_name = run_name or f"{timestamp}-{suite_name}-{tools_preset}-{uuid.uuid4().hex[:8]}"
    if not re.fullmatch(r"[A-Za-z0-9_-]+", job_name):
        raise ValueError("run name may contain only letters, digits, underscores and hyphens")
    wall_seconds = suite.get("wall_seconds", run.get("wall_seconds"))
    if wall_seconds is not None and (type(wall_seconds) is not int or wall_seconds <= 0):
        raise ValueError("wall_seconds must be a positive integer when configured")
    concurrency = run.get("concurrency", 1)
    if type(concurrency) is not int or concurrency < 1:
        raise ValueError("run.concurrency must be a positive integer")
    run = {**run, "attempts": count, "concurrency": concurrency, "wall_seconds": wall_seconds}
    agent = {"model_name": model["name"], "base_url": model["base_url"],
             "model_api_key_name": model["api_key_env"],
             "model_api_format": model["api_format"], "import_path": IMPORT_PATH}
    binary_path = (ROOT / medha["binary"]).resolve()
    binary = linux_binary(binary_path) if binary_path.is_file() else None
    protocol = {"openai_responses": "open-ai-responses",
                "openai_chat_completions": "open-ai-chat",
                "anthropic_messages": "anthropic"}.get(model["api_format"])
    if protocol is None:
        raise ValueError("Medha adapter currently supports OpenAI Chat/Responses and Anthropic")
    kwargs = {"binary": str(binary_path), "protocol": protocol,
              "reasoning_effort": model["effort"],
              "commit_changes": suite.get("commit_changes", False),
              "tools_preset": tools_preset,
              "autonomy": autonomy,
              "approval_mode": medha.get("approval_mode", "benchmark")}
    agent["kwargs"] = kwargs
    if wall_seconds is not None:
        agent["override_timeout_sec"] = wall_seconds
        kwargs["wall_seconds"] = wall_seconds
    for limit in ("max_turns", "max_tokens"):
        if limit in medha:
            kwargs[limit] = medha[limit]
    if model.get("source") == "medha-default":
        kwargs["auth_helper"] = str((ROOT / medha["auth_helper"]).resolve())
        kwargs["profile_sha256"] = model["selected"]["profile_sha256"]
        agent.pop("model_api_key_name")
    if binary:
        kwargs["binary_sha256"] = binary["sha256"]
    if model.get("max_context_tokens"):
        kwargs["max_context_tokens"] = model["max_context_tokens"]
    if model.get("max_output_tokens"):
        kwargs["max_output_tokens"] = model["max_output_tokens"]

    if isinstance(suite.get("dataset"), dict):
        dataset = dict(suite["dataset"])
        if not dataset.get("repo"):
            for key in ("path", "registry_path", "download_dir"):
                if dataset.get(key):
                    dataset[key] = str((ROOT / dataset[key]).resolve())
    elif "dataset" in suite:
        dataset = {"name": suite["dataset"], "version": suite.get("version")}
    else:
        path = (ROOT / suite["path"]).resolve()
        if suite.get("git_url") and path.exists():
            if git_revision(path) != suite["git_revision"]:
                raise ValueError("Dataset checkout does not match its pinned revision; run fetch")
            changed = subprocess.check_output(["git", "-C", str(path), "status", "--porcelain"],
                                              text=True)
            if changed.strip():
                raise ValueError("Dataset checkout is dirty; use a clean pinned checkout")
            path /= suite.get("tasks_subdir", "tasks")
        elif suite.get("git_url"):
            path /= suite.get("tasks_subdir", "tasks")
        dataset = {"path": str(path)}
    if (dataset.get("name") or dataset.get("repo")) and (
        not (pin := dataset.get("version") or dataset.get("ref"))
        or pin in {"latest", "main", "master", "HEAD"}
    ):
        raise ValueError("Pin the dataset version or repository revision")
    for selector in ("task_names", "exclude_task_names"):
        if selector in suite:
            dataset[selector] = suite[selector]
    selected = max_tasks if max_tasks is not None else suite.get("max_tasks")
    if selected:
        dataset["n_tasks"] = selected
    environment = suite["environment"]
    environment = {"type": environment} if isinstance(environment, str) else environment
    # Each build is uploaded once to this Modal volume, and every Modal sandbox reads it from there.
    volume = medha.get("binary_volume")
    if volume and environment.get("type") == "modal":
        environment.setdefault("kwargs", {}).setdefault("volumes", {})[VOLUME_MOUNT] = volume
        kwargs["binary_volume"] = VOLUME_MOUNT
    job = {"job_name": job_name, "jobs_dir": str(ROOT / "jobs"), "n_attempts": count,
           "n_concurrent_trials": concurrency, "environment": environment,
           "agents": [agent], "datasets": [dataset]}
    setup_multiplier = run.get("agent_setup_timeout_multiplier")
    if setup_multiplier is not None:
        if isinstance(setup_multiplier, bool) or not isinstance(setup_multiplier, (int, float)) \
                or setup_multiplier <= 0:
            raise ValueError("run.agent_setup_timeout_multiplier must be a positive number")
        job["agent_setup_timeout_multiplier"] = setup_multiplier
    manifest = {"schema_version": 1, "created_at": datetime.now(timezone.utc).isoformat(),
                "job_name": job_name, "suite": suite_name, "harness": "medha",
                "model": model, "run": run, "binary": binary, "tools_preset": tools_preset,
                "autonomy": autonomy,
                "runner": "harbor==0.25.0", "suite_config": suite, "dataset": dataset,
                "profile_sha256": hashlib.sha256(json.dumps(profile, sort_keys=True).encode()).hexdigest(),
                "measurement_note": "Medha's own ACP/backend/tool loop; usage captured at its configured endpoint."}
    return job, manifest


def validate_job(job: dict) -> dict:
    os.environ.setdefault("LITELLM_LOCAL_MODEL_COST_MAP", "True")
    from harbor.models.job.config import DatasetConfig, JobConfig
    for dataset in job["datasets"]:
        unknown = set(dataset) - DatasetConfig.model_fields.keys()
        if unknown:
            raise ValueError(f"Unknown Harbor dataset setting(s): {', '.join(sorted(unknown))}")
    return JobConfig.model_validate(job).model_dump(mode="json", exclude_none=True)


def write_plan(job: dict, manifest: dict) -> Path:
    destination = ROOT / "plans" / job["job_name"]
    destination.mkdir(parents=True, exist_ok=False)
    (destination / "job.json").write_text(json.dumps(job, indent=2) + "\n")
    (destination / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return destination


def build_auth() -> Path:
    destination = ROOT / "dist/host"
    destination.mkdir(parents=True, exist_ok=True)
    subprocess.run(["cargo", "build", "--manifest-path", str(ROOT / "auth-helper/Cargo.toml"),
                    "--target-dir", str(ROOT.parent / "target")], check=True)
    import shutil
    name = "medha-bench-auth.exe" if sys.platform == "win32" else "medha-bench-auth"
    shutil.copy2(ROOT.parent / "target/debug" / name, destination / name)
    return destination / name
