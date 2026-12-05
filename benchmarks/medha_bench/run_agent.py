"""Container-side launcher; deliberately has no dependency on Harbor."""

from __future__ import annotations

import argparse
import json
import os
import signal
import sqlite3
import subprocess
import shutil
import sys
import tempfile
import time
from contextlib import suppress
from pathlib import Path

from .meter import Meter


def stop_process(process: subprocess.Popen | None) -> None:
    if process is None or process.poll() is not None:
        return
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def export_events(home: Path, destination: Path) -> None:
    with destination.open("w") as output:
        for database in sorted(home.glob("projects/*/events.db")):
            connection = sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)
            try:
                for event_id, session, kind, payload, ts in connection.execute(
                    "SELECT id, session_id, kind, payload, ts FROM events ORDER BY rowid"
                ):
                    output.write(json.dumps({"id": event_id, "session": session, "kind": kind,
                                             "payload": json.loads(payload), "ts": ts}) + "\n")
            finally:
                connection.close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True)
    parser.add_argument("--logs-dir", type=Path, required=True)
    parser.add_argument("--instruction-file", type=Path, required=True)
    parser.add_argument("--wall-seconds", type=int)
    parser.add_argument("--commit", action="store_true")
    parser.add_argument("--auth-seed", type=Path)
    parser.add_argument("--approval-mode", choices=("benchmark", "deny"), required=True)
    args = parser.parse_args(argv)
    args.logs_dir.mkdir(parents=True, exist_ok=True)
    private_home = tempfile.TemporaryDirectory(prefix="medha-bench-home-")
    home = Path(private_home.name)
    env = os.environ.copy()
    upstream_auth = None
    if args.auth_seed:
        # Only the selected connection is present. Secrets never enter synced logs.
        env.pop("MEDHA_API_KEY", None)
        saved_profile = (args.auth_seed / "config.toml").is_file()
        if saved_profile:
            env.pop("MEDHA_AUTH", None)
            env.pop("MEDHA_HEADERS_JSON", None)
        env.update(json.loads((args.auth_seed / "env.json").read_text()))
        if not saved_profile:
            key = env.pop("MEDHA_API_KEY")
            if env["MEDHA_AUTH"] == "x-api-key":
                upstream_auth = ("X-Api-Key", key)
            else:
                upstream_auth = ("Authorization", f"Bearer {key}")
            env["MEDHA_AUTH"] = "none"
        for name in ("config.toml", "credentials.toml"):
            source = args.auth_seed / name
            if source.is_file():
                shutil.copy2(source, home / name)
        shutil.rmtree(args.auth_seed)
    env["MEDHA_HOME"] = str(home)
    env["MEDHA_SANDBOX"] = "host"  # outer benchmark container is the sandbox
    env["RUST_LOG"] = "info"
    env["NO_COLOR"] = "1"
    env.setdefault("MEDHA_MODE", "normal")
    # The meter's setting, not Medha's: Medha itself still sends whatever limit it chooses.
    reply_limit = env.pop("BENCH_METER_MAX_OUTPUT", None)
    meter = Meter(env["MEDHA_BASE_URL"], args.logs_dir / "requests.jsonl",
                  upstream_auth=upstream_auth, pinned_model=env.get("MEDHA_MODEL"),
                  max_output_tokens=int(reply_limit) if reply_limit else None)
    env["MEDHA_BASE_URL"] = meter.base_url
    meter.start()
    started = time.monotonic()
    child = None
    backend = None
    code = None
    previous = {}
    pid_file = args.logs_dir / ".medha-launcher.pid"

    def stop(signum: int, _frame: object) -> None:
        raise InterruptedError(signum)

    try:
        for signum in (signal.SIGINT, signal.SIGTERM):
            previous[signum] = signal.signal(signum, stop)
        pid_file.write_text(str(os.getpid()))
        with (args.logs_dir / "backend.log").open("wb") as output:
            backend = subprocess.Popen([args.binary, "serve"], env=env, stdin=subprocess.DEVNULL,
                                       stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
        deadline = time.monotonic() + 20
        while not all((home / "serve" / name).is_file() for name in ("address", "token")):
            if backend.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("Medha backend did not start; see backend.log")
            time.sleep(0.05)
        command = [sys.executable, "-m", "medha_bench.acp_driver", "--binary", args.binary,
                   "--instruction-file", str(args.instruction_file), "--approval-mode",
                   args.approval_mode, "--approval-log", str(args.logs_dir / "approvals.jsonl")]
        with (args.logs_dir / "medha.txt").open("wb") as output:
            child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                                     stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                code = child.wait(timeout=args.wall_seconds)
            except subprocess.TimeoutExpired:
                code = 124
    except InterruptedError as error:
        code = 128 + error.args[0]
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)
        try:
            stop_process(child)
            stop_process(backend)
            metrics = {"schema_version": 1, "usage": meter.stop(),
                       "agent_elapsed_s": time.monotonic() - started,
                       "exit_code": child.returncode if child is not None else None,
                       "instrumentation": "loopback_http_usage_meter",
                       "approval_mode": args.approval_mode}
            (args.logs_dir / "metrics.json").write_text(json.dumps(metrics, indent=2) + "\n")
            try:
                export_events(home, args.logs_dir / "events.jsonl")
            except (sqlite3.Error, ValueError) as error:
                (args.logs_dir / "event-export-error.txt").write_text(type(error).__name__ + "\n")
            if args.commit and code is not None:
                # DeepSWE grades committed changes, including partial work on timeout.
                subprocess.run(["git", "add", "-A"], check=True)
                subprocess.run(["git", "-c", "user.name=Benchmark Agent", "-c",
                                "user.email=benchmark@localhost", "commit", "--allow-empty", "-m",
                                "Benchmark task result"], check=True, stdout=subprocess.DEVNULL)
        finally:
            pid_file.unlink(missing_ok=True)
            private_home.cleanup()
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    raise SystemExit(main())
