"""Summarize official runner results without dropping failures or inventing usage."""

from __future__ import annotations

import json
import random
import statistics
from collections import defaultdict
from datetime import datetime
from pathlib import Path


def load_trials(directory: Path, agent: str | None = None) -> list[dict]:
    files = [directory] if directory.is_file() else sorted(directory.rglob("result.json"))
    trials = {}
    expected = None
    for path in files:
        value = json.loads(path.read_text())
        if "task_name" not in value:
            if path.parent == directory and "n_total_trials" in value:
                expected = value["n_total_trials"]
            continue
        identity = str(value.get("id", path.resolve()))
        if identity in trials:
            raise ValueError(f"Duplicate trial {identity}; choose a single job directory")
        trials[identity] = value
    if not trials:
        raise ValueError(f"No per-trial result.json files found in {directory}")
    incomplete = expected is None or expected != len(trials)
    output = []
    for value in trials.values():
        info = value.get("agent_info") or {}
        name = info.get("name", "unknown")
        if agent and name != agent:
            continue
        usage = value.get("agent_result") or {}
        metadata = usage.get("metadata") or {}
        model = info.get("model_info") or {}
        model_id = "/".join(str(model[k]) for k in ("provider", "name") if model.get(k))
        if not model_id:
            model_id = value.get("config", {}).get("agent", {}).get("model_name", "unknown")
        rewards = (value.get("verifier_result") or {}).get("rewards") or {}
        # Preserve task failures, timeouts and startup errors in the denominator.
        passed = rewards.get("reward") == 1
        execution = value.get("agent_execution") or {}
        elapsed = None
        if execution.get("started_at") and execution.get("finished_at"):
            elapsed = (datetime.fromisoformat(execution["finished_at"])
                       - datetime.fromisoformat(execution["started_at"])).total_seconds()
        inp, out = usage.get("n_input_tokens"), usage.get("n_output_tokens")
        if any(type(number) is not int or number < 0 for number in (inp, out)):
            inp = out = None
        own = metadata.get("medha_bench") or {}
        if own and not own.get("usage", {}).get("complete"):
            inp = out = None
        configuration = value.get("config") or {}
        agent_config = configuration.get("agent") or {}
        kwargs = agent_config.get("kwargs") or {}
        settings = {key: kwargs.get(key) for key in ("reasoning_effort", "max_context_tokens", "max_output_tokens",
                    "wall_seconds", "max_turns", "max_tokens", "approval_mode", "autonomy")}
        settings.update(endpoint=agent_config.get("base_url"),
                        api_format=agent_config.get("model_api_format"),
                        timeout=agent_config.get("override_timeout_sec"))
        output.append({"task": value["task_name"], "checksum": value.get("task_checksum"),
                       "trial": value.get("trial_name"), "agent": name,
                       "version": info.get("version"), "model": model_id,
                       "binary": metadata.get("binary_sha256"), "passed": passed,
                       "input_tokens": inp, "output_tokens": out,
                       "total_tokens": inp + out if inp is not None else None,
                       "elapsed_s": elapsed, "error": (value.get("exception_info") or {}).get("exception_type"),
                       "model_calls": (own.get("usage") or {}).get("requests"),
                       "model_s": (own.get("usage") or {}).get("model_s"),
                       "model_s_at_reference": (own.get("usage") or {}).get("model_s_at_reference"),
                       "approval_mode": own.get("approval_mode"),
                       "tools_preset": kwargs.get("tools_preset"), "autonomy": kwargs.get("autonomy"),
                       "job_incomplete": incomplete,
                       "expected_trials": expected, "settings": json.dumps(settings, sort_keys=True)})
    if not output:
        raise ValueError(f"No trials match agent {agent!r}")
    return output


# The leaderboard's outcome rules (hlb/scoring.py outcome, provider_failed, unfinished, SANDBOX_FAILURE).
PROVIDER_FAILURE = {429, *range(500, 600)}
SANDBOX_FAILURE = {"EnvironmentStartTimeoutError", "DockerfileReplayError", "MeterStartError", "OSPrepError",
                   "NetworkPolicyError", "SandboxError", "ReadTimeout", "RemoteProtocolError", "ConnectError",
                   "ConnectTimeout", "ReadError", "WriteError", "WriteTimeout", "PoolTimeout"}
# The agent hung up on a stream itself: its own decision, never the provider's (client_disconnected).
CLIENT_HUNG_UP = {"BrokenPipeError", "ConnectionResetError"}
# Medha's words for a call the provider never answered, which the meter cannot log while it is open.
NO_RESPONSE_HEADERS = "did not return response headers"


def outcome(trial_dir: Path) -> str:
    """'pass', 'fail', 'infra' or 'running' for one trial, as the leaderboard scores its peers. Its answer-key
    rule (a fail whatever the reward) needs its detector and is checked separately with atif-scan."""
    trial_dir = Path(trial_dir)
    result = trial_dir / "result.json"
    if not result.is_file() or not json.loads(result.read_text()).get("finished_at"):
        return "running"
    exception = None
    if (trial_dir / "exception.txt").is_file():
        last = (trial_dir / "exception.txt").read_text().strip().splitlines()[-1]
        exception = last.split(":", 1)[0].rsplit(".", 1)[-1]
    requests = trial_dir / "agent" / "requests.jsonl"
    lines = [json.loads(line) for line in requests.read_text().splitlines()] if requests.is_file() else []
    calls = [line for line in lines if "event" not in line]
    calls.sort(key=lambda c: (c.get("started") or 0) + (c.get("elapsed_s") or 0))
    # A call still open at the end with no response header is the provider's silence, not the agent's stop.
    closed = {c.get("request_id") for c in calls}
    answering = {line["call"] for line in lines if line.get("event") == "call_answering"}
    open_unanswered = any(line.get("event") == "call_open" and line["call"] not in closed
                          and line["call"] not in answering for line in lines)
    if exception not in (None, "AgentTimeoutError") and not calls and not open_unanswered:
        return "infra"
    if open_unanswered:
        return "infra"
    last = calls[-1] if calls else {}
    hung_up = last.get("error_type") in CLIENT_HUNG_UP
    unanswered = last.get("http_status") is None and bool(last) and not hung_up
    unfinished = (last.get("http_status") == 200 and last.get("input_tokens") is None
                  and last.get("output_tokens") is None and not last.get("finish_reason") and not hung_up)
    log = trial_dir / "agent" / "medha.txt"
    still_waiting = log.is_file() and NO_RESPONSE_HEADERS in log.read_text(errors="replace")
    if last.get("http_status") in PROVIDER_FAILURE or unanswered or unfinished or still_waiting:
        return "infra"
    reward = None
    if (trial_dir / "verifier" / "reward.json").is_file():
        reward = json.loads((trial_dir / "verifier" / "reward.json").read_text()).get("reward")
    elif (trial_dir / "verifier" / "reward.txt").is_file():
        reward = float((trial_dir / "verifier" / "reward.txt").read_text().strip() or 0)
    if exception in SANDBOX_FAILURE or (reward is not None and reward < 0):
        return "infra"
    return "pass" if (reward or 0) >= 1 else "fail"


def summarize(rows: list[dict]) -> dict:
    successes = [row for row in rows if row["passed"]]
    known = [row for row in rows if row["total_tokens"] is not None]
    elapsed = [row["elapsed_s"] for row in successes if row["elapsed_s"] is not None]
    denominator = max([len(rows), *(r.get("expected_trials") or 0 for r in rows)])
    complete = len(known) == denominator
    total = sum(row["total_tokens"] for row in known) if complete else None
    return {"trials": denominator, "recorded_trials": len(rows), "solved": len(successes),
            "pass_at_1": len(successes) / denominator, "errors": sum(bool(r["error"]) for r in rows),
            "job_incomplete": any(r["job_incomplete"] for r in rows),
            "known_usage_trials": len(known), "total_tokens": total,
            "observed_tokens": sum(row["total_tokens"] for row in known),
            "tokens_per_solved": total / len(successes) if total is not None and successes else None,
            "model_calls_p50": median_of(rows, "model_calls"),
            "model_s_p50": median_of(rows, "model_s"),
            "model_s_at_reference_p50": median_of(rows, "model_s_at_reference"),
            "success_time_p50_s": statistics.median(elapsed) if elapsed else None,
            "success_time_p95_s": percentile(elapsed, 0.95) if elapsed else None}


def median_of(rows: list[dict], key: str) -> float | None:
    """Median over trials that recorded `key`; unknown stays unknown."""
    values = [row[key] for row in rows if row.get(key) is not None]
    return statistics.median(values) if values else None


def percentile(values: list[float], fraction: float) -> float:
    values = sorted(values)
    position = (len(values) - 1) * fraction
    low = int(position)
    return values[low] + (values[min(low + 1, len(values) - 1)] - values[low]) * (position - low)


def compare(baseline: list[dict], candidate: list[dict], *, tolerance: float = 0.0) -> dict:
    warnings = []
    for rows in (baseline, candidate):
        for field in ("agent", "version", "model", "binary", "approval_mode", "tools_preset"):
            if len({row.get(field) for row in rows}) != 1:
                warnings.append(f"Mixed {field} within one comparison arm")
    if {row["model"] for row in baseline} != {row["model"] for row in candidate}:
        warnings.append("Models differ: this is not a fixed-model harness comparison")
    if {r.get("settings") for r in baseline} != {r.get("settings") for r in candidate}:
        warnings.append("Endpoint, reasoning, budgets or permission settings differ")
    grouped = []
    for rows in (baseline, candidate):
        tasks = defaultdict(list)
        for row in rows:
            tasks[(row["task"], row["checksum"])].append(row)
        grouped.append(tasks)
    left, right = grouped
    if set(left) != set(right):
        warnings.append("Task names/checksums differ; task sets must match exactly")
    if any(len(left[key]) != len(right.get(key, [])) for key in left):
        warnings.append("Attempt counts differ across matched tasks")
    if any(row["checksum"] is None for row in baseline + candidate):
        warnings.append("Missing task checksum")
    if any(row["job_incomplete"] for row in baseline + candidate):
        warnings.append("At least one job is incomplete; finish or account for every scheduled trial")
    a, b = summarize(baseline), summarize(candidate)
    savings = None
    if a["total_tokens"] and b["total_tokens"] is not None:
        savings = 1 - b["total_tokens"] / a["total_tokens"]
    else:
        warnings.append("Token usage is missing; total-token savings are unknown")
    differences = []
    for key in sorted(set(left) & set(right)):
        differences.append(statistics.mean(r["passed"] for r in right[key])
                           - statistics.mean(r["passed"] for r in left[key]))
    interval = None
    if differences:
        rng = random.Random(0)
        boot = [statistics.mean(rng.choices(differences, k=len(differences))) for _ in range(2000)]
        interval = [percentile(boot, 0.025), percentile(boot, 0.975)]
    return {"baseline": a, "candidate": b, "matched_tasks": len(differences),
            "pass_rate_difference": b["pass_at_1"] - a["pass_at_1"],
            "paired_task_bootstrap_95_ci": interval, "total_token_savings": savings,
            "quality_tolerance": tolerance, "warnings": warnings,
            "observed_55_percent_candidate": (not warnings and savings is not None and savings >= .55
                                              and interval is not None and interval[0] >= -tolerance),
            "interpretation": "Pilot evidence only. Provider load, authentication route, reasoning "
                              "and approval settings require trace review before capability claims."}
