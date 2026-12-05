"""Local preparation and explicit execution of benchmark jobs."""

from __future__ import annotations

import argparse
import importlib.metadata
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from .config import AUTONOMY_MODES, ROOT, build_auth, make_plan, read_profile, validate_job, write_plan


def load_environment() -> None:
    from dotenv import load_dotenv
    load_dotenv(ROOT / ".env", override=False)


def doctor(profile: dict | None) -> int:
    issues = []
    print(f"Python: {sys.version.split()[0]}; Harbor: {importlib.metadata.version('harbor')}")
    docker = shutil.which("docker")
    if docker:
        result = subprocess.run([docker, "info", "--format", "{{.OSType}}/{{.Architecture}}"],
                                capture_output=True, text=True, timeout=15)
        if result.returncode:
            issues.append("Docker daemon is unavailable; start Docker before local trials/builds")
        else:
            print("Docker:", result.stdout.strip())
    else:
        issues.append("Docker CLI is missing")
    if profile:
        model = profile["model"]
        print("Fixed model:", model["name"])
        print("Authentication:", model.get("auth", "configured API endpoint"))
        binary = ROOT / profile["medha"]["binary"]
        if not binary.is_file():
            issues.append(f"Linux Medha binary is missing: {binary}")
        print("Approval mode:", profile["medha"].get("approval_mode", "benchmark"))
    for issue in issues:
        print("NEEDS SETUP:", issue)
    return 1 if issues else 0


def fetch(profile: dict, suite: str) -> None:
    spec = profile["suites"][suite]
    if not spec.get("git_url"):
        raise ValueError("This suite is bundled locally or downloaded by Harbor; no git fetch needed")
    path = ROOT / spec["path"]
    created = not path.exists()
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", "--filter=blob:none", "--no-checkout",
                        spec["git_url"], str(path)], check=True)
    uninitialized = {entry.name for entry in path.iterdir()} == {".git"}
    if not created and not uninitialized and subprocess.check_output(
            ["git", "-C", str(path), "status", "--porcelain"], text=True).strip():
        raise ValueError("Dataset checkout has local changes; refusing to overwrite it")
    if not uninitialized and subprocess.check_output(
        ["git", "-C", str(path), "rev-parse", "HEAD"], text=True
    ).strip() == spec["git_revision"]:
        print(path)
        return
    subprocess.run(["git", "-C", str(path), "fetch", "origin", spec["git_revision"]], check=True)
    subprocess.run(["git", "-C", str(path), "checkout", "--detach", spec["git_revision"]], check=True)


def saved_model_key(helper: Path, endpoint: str) -> str | None:
    if not helper.is_file():
        return None
    metadata = json.loads(subprocess.check_output([str(helper), "describe"], text=True))
    if metadata["base_url"].rstrip("/") != endpoint.rstrip("/"):
        raise ValueError("Saved Medha endpoint differs from the benchmark endpoint")
    with tempfile.TemporaryDirectory(prefix="medha-bench-key-") as directory:
        snapshot = json.loads(subprocess.check_output([str(helper), "snapshot", directory], text=True))
        if snapshot["profile_sha256"] != metadata["profile_sha256"]:
            raise ValueError("Saved Medha model changed while resolving the benchmark credential")
        return json.loads((Path(directory) / "env.json").read_text()).get("MEDHA_API_KEY")


def ensure_in_volume(modal: Path, volume: str, binary: Path, digest: str) -> None:
    """Puts this build into the Modal volume under its checksum, unless it is there already."""
    remote = f"/{digest}/medha"
    if subprocess.run([str(modal), "volume", "ls", volume, remote],
                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
        return
    # Creating a volume that exists fails; whether it exists shows on the upload that follows.
    subprocess.run([str(modal), "volume", "create", volume],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    subprocess.run([str(modal), "volume", "put", volume, str(binary), remote], check=True)


def run_job(job: dict, manifest: dict, auth_helper: str | None = None) -> int:
    if (ROOT / "jobs" / job["job_name"]).exists():
        raise ValueError("Job name already exists; choose a new name to avoid cached/merged results")
    env = os.environ.copy()
    for agent in job["agents"]:
        kwargs = agent.get("kwargs", {})
        if agent.get("import_path") and not manifest["binary"]:
            raise ValueError("Build/provide the Linux Medha binary before running: medha-bench build")
        key_env = agent.get("model_api_key_name")
        if key_env and not kwargs.get("auth_helper") and not env.get(key_env):
            key = saved_model_key(ROOT / auth_helper, agent["base_url"]) if auth_helper else None
            if not key:
                raise ValueError(f"Missing configured credential environment variable: {key_env}")
            env[key_env] = key
    volumes = job["environment"].get("kwargs", {}).get("volumes", {})
    for agent in job["agents"]:
        mount = agent.get("kwargs", {}).get("binary_volume")
        if mount:
            ensure_in_volume(Path(sys.executable).with_name("modal"), volumes[mount],
                             Path(agent["kwargs"]["binary"]), manifest["binary"]["sha256"])
    dataset = job["datasets"][0]
    local = dataset.get("path") if not dataset.get("repo") else None
    if local and not Path(local).is_dir():
        raise ValueError("Dataset is not present; run medha-bench fetch for the pinned suite first")
    destination = write_plan(job, manifest)
    executable = Path(sys.executable).with_name("harbor")
    if not executable.is_file():
        raise ValueError("Install the pinned benchmark environment with uv sync --frozen")
    command = [sys.executable, "-m", "medha_bench.harbor_run", "run", "--config", str(destination / "job.json")]
    print("Launching", job["job_name"], "with", manifest["model"]["name"], flush=True)
    if job["environment"]["type"] == "docker" and manifest["binary"]:
        env.setdefault("DOCKER_DEFAULT_PLATFORM", f"linux/{manifest['binary']['architecture']}")
    return subprocess.call(command, env=env)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("doctor", "plan", "run", "fetch"):
        sub = commands.add_parser(command)
        sub.add_argument("--config", type=Path, default=ROOT / "configs/default.toml")
        if command in {"plan", "run", "fetch"}:
            sub.add_argument("--suite", default="smoke")
        if command in {"plan", "run"}:
            sub.add_argument("--attempts", type=int)
            sub.add_argument("--max-tasks", type=int)
            sub.add_argument("--name")
            sub.add_argument("--tools-preset", choices=("minimal", "full"))
            sub.add_argument("--autonomy", choices=AUTONOMY_MODES)
            if command == "plan":
                sub.add_argument("--write", action="store_true")
    commands.add_parser("build-auth")
    sub = commands.add_parser("build")
    sub.add_argument("--platform", default="linux/amd64")
    sub.add_argument("--image")
    sub = commands.add_parser("summary")
    sub.add_argument("job", type=Path)
    sub.add_argument("--output", type=Path, help="write a shareable Markdown report")
    sub = commands.add_parser("compare")
    sub.add_argument("baseline", type=Path)
    sub.add_argument("candidate", type=Path)
    sub.add_argument("--baseline-agent")
    sub.add_argument("--candidate-agent")
    sub.add_argument("--quality-tolerance", type=float, default=0.0)
    sub.add_argument("--output", type=Path)
    sub = commands.add_parser("check-plumbing")
    sub.add_argument("--agent", choices=("oracle", "nop"), default="oracle")
    args = parser.parse_args(argv)
    load_environment()
    try:
        if args.command == "build-auth":
            print(build_auth())
        elif args.command == "build":
            from .build import build
            print(build(args.platform, args.image))
        elif args.command == "check-plumbing":
            executable = Path(sys.executable).with_name("harbor")
            return subprocess.call([str(executable), "run", "-p", str(ROOT / "tasks/smoke"),
                                    "-a", args.agent, "-k", "1", "-n", "1",
                                    "-o", str(ROOT / "jobs")])
        elif args.command in {"summary", "compare"}:
            from .results import compare, load_trials, summarize
            if args.command == "summary":
                rows = load_trials(args.job)
                report = {}
                for label in sorted({r["agent"] for r in rows}):
                    report[label] = summarize([r for r in rows if r["agent"] == label])
                if args.output:
                    from .report import write_report
                    write_report(rows, args.output, args.job)
            else:
                if not 0 <= args.quality_tolerance <= 1:
                    raise ValueError("quality tolerance is a fraction between 0 and 1")
                report = compare(load_trials(args.baseline, args.baseline_agent),
                                 load_trials(args.candidate, args.candidate_agent),
                                 tolerance=args.quality_tolerance)
                if args.output:
                    args.output.parent.mkdir(parents=True, exist_ok=True)
                    args.output.write_text(json.dumps(report, indent=2) + "\n")
            print(json.dumps(report, indent=2))
        else:
            profile = read_profile(args.config, resolve_default=args.command != "fetch")
            if args.command == "doctor":
                return doctor(profile)
            if args.command == "fetch":
                fetch(profile, args.suite)
            else:
                if args.tools_preset:
                    profile["medha"]["tools_preset"] = args.tools_preset
                if args.autonomy:
                    profile["medha"]["autonomy"] = args.autonomy
                job, manifest = make_plan(profile, args.suite,
                                          attempts=args.attempts, max_tasks=args.max_tasks,
                                          run_name=args.name)
                validate_job(job)
                if args.command == "run":
                    return run_job(job, manifest, profile["medha"].get("auth_helper"))
                if args.write:
                    print(write_plan(job, manifest))
                else:
                    print(json.dumps({"job": job, "manifest": manifest}, indent=2))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Benchmark setup error: {error}", file=sys.stderr)
        return 2
    return 0
