"""Medha against the leaderboard's peers, task by task, scored and counted the way the leaderboard does.

Outcomes follow its rules (medha_bench.results.outcome). Calls are model requests from the meter, never tool
actions. Every summary is a median against a median; no harness is represented by its best attempt.
"""
import collections, csv, json, os, statistics as st, sys
from datetime import datetime

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, ".."))
from medha_bench.results import outcome  # noqa: E402
from board import cost  # noqa: E402  the board's one price, for Medha and peers alike

JOBS = os.path.join(HERE, "..", "jobs")


def harbor_agent_s(trial_dir):
    phase = json.load(open(os.path.join(trial_dir, "result.json")))["agent_execution"]
    at = lambda s: datetime.fromisoformat(s.replace("Z", "+00:00"))
    return (at(phase["finished_at"]) - at(phase["started_at"])).total_seconds() if phase else None


def usage(trial_dir):
    """The trial's totals; a trial stopped before writing them is summed from its request log, as the meter sums."""
    metrics = os.path.join(trial_dir, "agent", "metrics.json")
    if os.path.isfile(metrics):
        return json.load(open(metrics))["usage"]
    log = os.path.join(trial_dir, "agent", "requests.jsonl")
    if not os.path.isfile(log):
        return None
    calls = [r for r in map(json.loads, filter(str.strip, open(log))) if "request_id" in r]
    known = [r for r in calls if r.get("input_tokens") is not None and r.get("output_tokens") is not None
             and r.get("finished")]
    return {"requests": len(calls), "complete": bool(calls) and len(known) == len(calls),
            "observed_input_tokens": sum(r["input_tokens"] for r in known),
            "observed_output_tokens": sum(r["output_tokens"] for r in known),
            "cached_input_tokens": sum(r.get("cached_input_tokens") or 0 for r in known),
            "model_s": sum(r.get("elapsed_s") or 0 for r in calls)}


def task_name(trial_dir):
    """The trial's task; Harbor cuts a long task name short in the folder's name."""
    result = os.path.join(trial_dir, "result.json")
    name = json.load(open(result)).get("task_name") if os.path.isfile(result) else None
    return (name or os.path.basename(trial_dir).rsplit("__", 1)[0]).rsplit("/", 1)[-1]


def medha_trials(runs):
    rows = []
    for run in runs:
        for name in sorted(os.listdir(os.path.join(JOBS, run))):
            trial_dir = os.path.join(JOBS, run, name)
            if "__" not in name or not os.path.isdir(trial_dir):
                continue
            row = {"task": task_name(trial_dir), "trial": name, "outcome": outcome(trial_dir)}
            u = usage(trial_dir) if row["outcome"] in ("pass", "fail") else None
            if u:
                # A call cut off at the time limit has no usage; what was observed is spent at least.
                inp, out = u["observed_input_tokens"], u["observed_output_tokens"]
                row.update(calls=u["requests"], inp=inp, out=out, cached=u["cached_input_tokens"] or 0, partial=not u.get("complete"),
                           cost=cost(inp, u["cached_input_tokens"] or 0, out),
                           model_s=u["model_s"], agent_s=harbor_agent_s(trial_dir))
            rows.append(row)
    return rows


def peer_trials(tasks):
    rows = []
    for r in csv.DictReader(open(os.path.join(HERE, "trials.csv"))):
        if not (r["model"].lower().endswith("deepseek-v4.1-flash") and r["effort"] == "high"
                and r["benchmark"] == "terminal-bench-2.1" and r["task"] in tasks and r["verdict"] in ("pass", "fail")):
            continue
        row = {"task": r["task"], "harness": r["harness"], "outcome": r["verdict"]}
        try:
            row.update(calls=float(r["calls"]), inp=float(r["input_tokens"]), out=float(r["output_tokens"]),
                       cost=cost(float(r["input_tokens"]), float(r["cached_tokens"]), float(r["output_tokens"])),
                       model_s=float(r["model_s"]), agent_s=float(r["agent_s"]))
        except (TypeError, ValueError):
            pass
        rows.append(row)
    return rows


def med(rows, key):
    values = [r[key] for r in rows if r.get(key) is not None]
    return st.median(values) if values else None


def fmt(x, digits=0):
    return "-" if x is None else (f"{x:.{digits}f}" if digits else f"{x:.0f}")


def main(runs):
    medha = medha_trials(runs)
    tasks = sorted({r["task"] for r in medha})
    peers = peer_trials(set(tasks))
    left_out = [r for r in medha if r["outcome"] in ("infra", "running")]
    print(f"Medha trials {len(medha)}: " + ", ".join(f"{k} {v}" for k, v in collections.Counter(r['outcome'] for r in medha).items()))
    for r in left_out:
        print(f"  not scored ({r['outcome']}): {r['trial']}")
    keys = ("calls", "out", "cost", "agent_s", "model_s")
    print(f"\n{'task':30}{'pass M':>8}{'pass P':>9}  " + "  ".join(f"{k + ' M/P (all)':>17}" for k in keys))
    ratios_all, ratios_pass = collections.defaultdict(list), collections.defaultdict(list)
    for task in tasks:
        m = [r for r in medha if r["task"] == task and r["outcome"] in ("pass", "fail")]
        p = [r for r in peers if r["task"] == task]
        mp, pp = [r for r in m if r["outcome"] == "pass"], [r for r in p if r["outcome"] == "pass"]
        line = f"{task:30}{len(mp):>4}/{len(m):<3}{len(pp):>5}/{len(p):<3} "
        for k in keys:
            a, b = med(m, k), med(p, k)
            line += f"{fmt(a, 3 if k == 'cost' else 0):>8}/{fmt(b, 3 if k == 'cost' else 0):<8} "
            if a and b:
                ratios_all[k].append(a / b)
            a2, b2 = med(mp, k), med(pp, k)
            if a2 and b2:
                ratios_pass[k].append(a2 / b2)
        print(line)
    for title, ratios in (("every scored attempt", ratios_all), ("passing attempts only", ratios_pass)):
        print(f"\nMedha median / peer median, geometric mean over tasks ({title}):")
        for k, v in ratios.items():
            print(f"  {k:8} x{st.geometric_mean(v):.2f}  (tasks {len(v)})")
    scored_m = [r for r in medha if r["outcome"] in ("pass", "fail")]
    print(f"\nPass rate, every scored attempt: Medha {sum(r['outcome'] == 'pass' for r in scored_m)}/{len(scored_m)}"
          f" = {100 * sum(r['outcome'] == 'pass' for r in scored_m) / len(scored_m):.0f}%")
    by_h = collections.defaultdict(list)
    for r in peers:
        by_h[r["harness"]].append(r)
    for h, rs in sorted(by_h.items(), key=lambda kv: -sum(r["outcome"] == "pass" for r in kv[1]) / len(kv[1])):
        print(f"  {h:18} {sum(r['outcome'] == 'pass' for r in rs)}/{len(rs)} = {100 * sum(r['outcome'] == 'pass' for r in rs) / len(rs):.0f}%")
    spend = sum(r.get("cost") or 0 for r in scored_m)
    print(f"\nMedha total token spend over scored attempts ${spend:.2f}; per solved ${spend / max(1, sum(r['outcome'] == 'pass' for r in scored_m)):.3f}")


if __name__ == "__main__":
    main(sys.argv[1:] or ["tb21-stage1-modal-20261127"])
