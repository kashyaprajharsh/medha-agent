"""Medha's event log as a Harbor trajectory (ATIF), so `harbor view` shows each step as it does for other agents.

One agent step per model call: its text, reasoning, tool calls, the results the model then read, and the
call's tokens. A sub-agent's own session becomes an embedded sub-trajectory under its parent.
"""

from __future__ import annotations

import json
import sys
from datetime import datetime, timezone
from pathlib import Path

SCHEMA = "ATIF-v1.7"


def _when(ts: float) -> str:
    return datetime.fromtimestamp(ts, timezone.utc).isoformat().replace("+00:00", "Z")


def _result_text(payload: dict) -> str:
    """What the model read: Medha's own view of the result, or the raw result when it has none."""
    if isinstance(payload.get("model_text"), str):
        return payload["model_text"]
    return json.dumps(payload.get("payload"), ensure_ascii=False)


def _model_of(identity: str | None) -> str | None:
    return identity.rsplit(":", 1)[-1] if identity else None


def _session(events: list[dict], session: str, agent: dict, effort: str | None) -> dict:
    steps: list[dict] = []
    results: dict[str, dict] = {}
    usage: dict | None = None
    model = None
    for event in events:
        kind, payload = event["kind"], event["payload"]
        if kind == "user.message":
            steps.append({"step_id": len(steps) + 1, "timestamp": _when(event["ts"]), "source": "user",
                          "message": payload.get("text", "")})
        elif kind == "context.usage":
            usage = payload
            model = _model_of(payload.get("identity")) or model
        elif kind == "model.message":
            parts = payload.get("parts", [])
            step = {"step_id": len(steps) + 1, "timestamp": _when(event["ts"]), "source": "agent",
                    "message": "\n".join(p["text"] for p in parts if p.get("type") == "text"),
                    "llm_call_count": 1}
            if model:
                step["model_name"] = model
            if effort:
                step["reasoning_effort"] = effort
            reasoning = "\n".join(p["text"] for p in parts if p.get("type") == "reasoning")
            if reasoning:
                step["reasoning_content"] = reasoning
            calls = [p for p in parts if p.get("type") == "tool_call"]
            if calls:
                step["tool_calls"] = [{"tool_call_id": c["id"], "function_name": c["tool"],
                                       "arguments": c.get("args") or {}} for c in calls]
                step["observation"] = {"results": []}
                for call in calls:
                    results[call["id"]] = step
            if usage:
                step["metrics"] = {"prompt_tokens": usage.get("prompt_tokens"),
                                   "completion_tokens": usage.get("completion_tokens"),
                                   "cached_tokens": usage.get("cached_prompt_tokens")}
                usage = None
            steps.append(step)
        elif kind == "tool.observation" and payload.get("intent_id") in results:
            owner = results.pop(payload["intent_id"])
            entry = {"source_call_id": payload["intent_id"], "content": _result_text(payload)}
            if payload.get("status") not in (None, "ok"):
                entry["extra"] = {"status": payload["status"]}
            owner["observation"]["results"].append(entry)
    agent_steps = [s for s in steps if s["source"] == "agent"]
    totals = {key: sum((s.get("metrics") or {}).get(key) or 0 for s in agent_steps)
              for key in ("prompt_tokens", "completion_tokens", "cached_tokens")}
    return {"schema_version": SCHEMA, "session_id": session,
            "agent": {**agent, **({"model_name": model} if model else {})},
            "steps": steps,
            "final_metrics": {"total_prompt_tokens": totals["prompt_tokens"],
                              "total_completion_tokens": totals["completion_tokens"],
                              "total_cached_tokens": totals["cached_tokens"],
                              "total_steps": len(steps)}}


def build(events: list[dict], *, agent_version: str, reasoning_effort: str | None = None) -> dict:
    """The main chat's trajectory, with each sub-agent's session embedded under it."""
    main = next((e["session"] for e in events if e["kind"] == "user.message"), None)
    tools = next((e["payload"].get("specs", []) for e in events
                  if e["kind"] == "context.tools" and e["session"] == main), [])
    agent = {"name": "medha", "version": agent_version,
             "tool_definitions": [{"type": "function", "function": {
                 "name": t["name"], "description": t.get("description", ""),
                 "parameters": t.get("schema", {})}} for t in tools]}
    by_session: dict[str, list[dict]] = {}
    for event in sorted(events, key=lambda e: e["ts"]):
        by_session.setdefault(event["session"], []).append(event)
    trajectory = _session(by_session.pop(main, []), main, agent, reasoning_effort)
    children = []
    for session, child in by_session.items():
        if any(e["kind"] == "model.message" for e in child):
            sub = _session(child, session, {"name": "medha", "version": agent_version}, reasoning_effort)
            sub["trajectory_id"] = session
            children.append(sub)
    if children:
        trajectory["subagent_trajectories"] = children
    return trajectory


def write(agent_dir: Path, *, agent_version: str, reasoning_effort: str | None = None) -> Path | None:
    """Write `trajectory.json` beside a trial's `events.jsonl`; None when the trial left no events."""
    source = agent_dir / "events.jsonl"
    if not source.is_file():
        return None
    events = [json.loads(line) for line in source.read_text().splitlines() if line.strip()]
    trajectory = build(events, agent_version=agent_version, reasoning_effort=reasoning_effort)
    from harbor.models.trajectories.trajectory import Trajectory
    Trajectory.model_validate(trajectory)
    target = agent_dir / "trajectory.json"
    target.write_text(json.dumps(trajectory, indent=1, ensure_ascii=False) + "\n")
    return target


def main(argv: list[str]) -> int:
    """Fill in trajectories for every trial of the given job folders."""
    written = 0
    for job in map(Path, argv):
        for result in sorted(job.glob("*/result.json")):
            value = json.loads(result.read_text())
            info = value.get("agent_info") or {}
            effort = ((value.get("config") or {}).get("agent") or {}).get("kwargs", {}).get("reasoning_effort")
            if write(result.parent / "agent", agent_version=str(info.get("version") or "unknown"),
                     reasoning_effort=effort):
                written += 1
    print(f"wrote {written} trajectories")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
