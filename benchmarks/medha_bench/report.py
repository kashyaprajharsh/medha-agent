"""Export measured results as a Markdown table plus machine-readable evidence."""

from __future__ import annotations

import json
from collections import defaultdict
from pathlib import Path

from .results import summarize


def write_report(rows: list[dict], destination: Path, evidence: Path) -> None:
    groups = defaultdict(list)
    for row in rows:
        groups[(row["agent"], row["version"], row["model"], row["binary"],
                row["approval_mode"], row.get("tools_preset"), row.get("autonomy"))].append(row)
    lines = ["# Measured agent benchmark results", "",
             f"Evidence: `{evidence.resolve()}`", "",
             "| Harness | Tools preset | Autonomy | Version / binary | Fixed model | Solved / trials | Pass@1 | Total tokens | Tokens / solved | Model calls p50 | Model s p50 | Model s p50 at reference | Success p50 / p95 seconds |",
             "|---|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    exports = []

    def number(value):
        return "unknown" if value is None else f"{value:,.1f}"

    for (agent, version, model, binary, approval, preset, autonomy), trials in sorted(groups.items(), key=lambda x: str(x[0])):
        stats = summarize(trials)
        identity = str(version or "unknown") + (f" / {binary[:12]}" if binary else "")
        lines.append(f"| {agent} ({approval or 'native policy'}) | {preset or 'unknown'} | {autonomy or 'unknown'} | {identity} | {model} | "
                     f"{stats['solved']} / {stats['trials']} | {100 * stats['pass_at_1']:.1f}% | "
                     f"{number(stats['total_tokens'])} | {number(stats['tokens_per_solved'])} | "
                     f"{number(stats['model_calls_p50'])} | {number(stats['model_s_p50'])} | "
                     f"{number(stats['model_s_at_reference_p50'])} | "
                     f"{number(stats['success_time_p50_s'])} / {number(stats['success_time_p95_s'])} |")
        exports.append({"agent": agent, "version": version, "model": model, "binary": binary,
                        "approval_mode": approval, "tools_preset": preset, "autonomy": autonomy, **stats})
    lines.extend(["", "Failures and timeout trials remain in the score and token denominator.",
                  "Total tokens include cached input once. Missing usage is unknown, never zero.",
                  "Latency describes the agent execution phase; setup and grading are separate.",
                  "Model s at reference prices each answer at one provider's measured speed (see the meter's",
                  "REFERENCE), so runs on different providers compare; raw model s depends on the provider.",
                  "Review endpoint, reasoning, permission settings,",
                  "task checksums and the runner lock before making a harness-efficiency claim.",
                  "A smoke task validates plumbing and is not an official benchmark score.", ""])
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text("\n".join(lines))
    destination.with_suffix(".json").write_text(json.dumps(exports, indent=2) + "\n")
