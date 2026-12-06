"""The leaderboard's views for one benchmark alone, with Medha as one more harness.

Performance, cost, tokens, latency, reliability and the Overall index, with the formulas of hlb/scoring.py:
a task scores the mean of its scored attempts and a harness the mean over tasks; cost, tokens and time are per
scored trial at the board's one price; ties come from a paired bootstrap over tasks (2,000 draws, the board's
seed, though not necessarily its task order, so a tie group may differ slightly); Overall is 70% score against
the best and 30% cheapness against the cheapest.

    python scoring/board_views.py <run> [--benchmark deep-swe] [--answer-keys FILE]
    python scoring/board_views.py --tb21 <run> --tb21-keys FILE --deepswe <run> [<rerun>] --deepswe-keys FILE

The second form is the leaderboard's main table over both benchmarks: the macro score, where each benchmark weighs
the same, its tie brackets and interval, cost and time over every scored trial, and the Pareto frontiers.

FILE is the answer-keys file, written by hand after reading every pass scan_medha.py flagged: a JSON list with one
{"trial", "step", "reason"} per pass that had access to the answer. Those trials count as fails.
"""
import argparse, collections, csv, json, math, os, random, statistics as st, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from stage_report import medha_trials  # noqa: E402  Medha's trials, outcome and usage, as stage_report reads them

NAMES = {"terminal-bench-2.1": "Terminal-Bench 2.1", "deep-swe": "DeepSWE v1.1"}
BENCH = "terminal-bench-2.1"  # set by --benchmark
RESAMPLES, SEED = 2000, 20261020  # hlb/scoring.py BOOTSTRAP_RESAMPLES, BOOTSTRAP_SEED
SCORE_WEIGHT = 70  # hlb/scoring.py OVERALL_DEFAULT_WEIGHT


def peer_trials(bench=None):
    rows = collections.defaultdict(list)
    for r in csv.DictReader(open(os.path.join(HERE, "trials.csv"))):
        if (r["benchmark"] == (bench or BENCH) and r["effort"] == "high" and r["model"].lower().endswith("deepseek-v4.1-flash")
                and r["verdict"] in ("pass", "fail")):
            num = lambda k: float(r[k]) if r[k] else None
            rows[r["harness"]].append({"task": r["task"], "attempt": r["attempt"], "pass": r["verdict"] == "pass",
                                       "cost": num("cost_usd"), "tokens": num("tokens"), "model_s": num("model_s"),
                                       "agent_s": num("agent_s"), "input": num("input_tokens"), "cached": num("cached_tokens")})
    return rows


def medha(runs, answer_keys):
    """Medha's scored trials; a later run's trial counts only in a slot an earlier run lost to infrastructure."""
    rows, lost = [], collections.Counter()
    for later, run in enumerate(runs):
        for r in medha_trials([run]):
            if r["outcome"] not in ("pass", "fail"):
                lost[r["task"]] += r["outcome"] == "infra" and not later
                continue
            if later:
                if not lost[r["task"]]:
                    continue
                lost[r["task"]] -= 1
            rows.append({"task": r["task"], "attempt": r["trial"],
                         "pass": r["outcome"] == "pass" and r["trial"] not in answer_keys,
                         "cost": r.get("cost"), "tokens": (r.get("inp") or 0) + (r.get("out") or 0),
                         "model_s": r.get("model_s"), "agent_s": r.get("agent_s"), "input": r.get("inp"),
                         "cached": r.get("cached")})
    return rows


def decided_fails(path):
    decisions = json.load(open(path))
    for d in decisions:
        if not (isinstance(d, dict) and d.get("trial") and isinstance(d.get("step"), int) and d.get("reason")):
            sys.exit(f"{path}: each decision needs the trial, the step that shows the access and the reason: {d!r}")
    return {d["trial"] for d in decisions}


def by_task(trials):
    out = collections.defaultdict(list)
    for t in trials:
        out[t["task"]].append(t)
    return out


def per_trial(trials, key):
    values = [t[key] for t in trials if t[key] is not None]
    return sum(values) / len(values) if values else None


def summary(trials):
    tasks = by_task(trials)
    three = [ts[:3] for ts in tasks.values() if len(ts) >= 3]
    return {
        "tasks": len(tasks), "trials": len(trials),
        "score": st.mean(st.mean(t["pass"] for t in ts) for ts in tasks.values()),
        "cost": per_trial(trials, "cost"), "tokens": per_trial(trials, "tokens"),
        "model_s": per_trial(trials, "model_s"), "agent_s": per_trial(trials, "agent_s"),
        "cache": cache_hit(trials),
        "all3": st.mean(all(t["pass"] for t in ts) for ts in three) if three else None,
        "mean3": st.mean(st.mean(t["pass"] for t in ts) for ts in three) if three else None,
        "any3": st.mean(any(t["pass"] for t in ts) for ts in three) if three else None,
    }


def cache_hit(trials):
    """The share of input tokens the provider served from its cache, over the trials that record both."""
    known = [t for t in trials if t.get("input") and t.get("cached") is not None]
    return sum(t["cached"] for t in known) / sum(t["input"] for t in known) if known else None


def draws(n, bench=None):
    rng = random.Random(f"{SEED}:{bench or BENCH}:{n}")
    return [rng.choices(range(n), k=n) for _ in range(RESAMPLES)]


def ci95(values):
    q = st.quantiles([round(v, 12) for v in values], n=40, method="inclusive")
    return q[0], q[-1]


def tie_groups(order, tied):
    groups, rest = [], list(order)
    while rest:
        head, *others = rest
        members = [h for h in others if tied(h, head)]
        groups.append([head, *members])
        rest = [h for h in others if h not in members]
    return groups


def ranks(groups):
    out, ahead = {}, 0
    for g in groups:
        for h in g:
            out[h] = (ahead + 1, len(g) > 1)
        ahead += len(g)
    return out


def score_ties(order, tasks_of):
    def tied(h, head):
        common = sorted(set(tasks_of[h]) & set(tasks_of[head]))
        diff = [st.mean(t["pass"] for t in tasks_of[h][k]) - st.mean(t["pass"] for t in tasks_of[head][k]) for k in common]
        return (lambda lo, hi: lo <= 0 <= hi)(*ci95([sum(diff[i] for i in d) / len(d) for d in draws(len(common))]))
    return tie_groups(order, tied)


def overall(names, tasks_of):
    common = sorted(set.intersection(*(set(tasks_of[h]) for h in names)))
    rows = {h: [(st.mean(t["pass"] for t in tasks_of[h][k]), sum(t["cost"] or 0 for t in tasks_of[h][k]), len(tasks_of[h][k]))
                for k in common] for h in names}

    def index(sample):
        score = {h: sum(rows[h][i][0] for i in sample) / len(sample) for h in names}
        cost = {h: sum(rows[h][i][1] for i in sample) / sum(rows[h][i][2] for i in sample) for h in names}
        best, cheap = max(score.values()) or 1, min(cost.values())
        return {h: SCORE_WEIGHT / 100 * 100 * score[h] / best + (1 - SCORE_WEIGHT / 100) * 100 * cheap / cost[h] for h in names}

    point = index(range(len(common)))
    boot = [index(d) for d in draws(len(common))]
    order = sorted(names, key=lambda h: -point[h])
    groups = tie_groups(order, lambda h, head: (lambda lo, hi: lo <= 0 <= hi)(*ci95([b[h] - b[head] for b in boot])))
    return point, order, groups


def leaderboard(medha_runs):
    """medha_runs: benchmark -> (runs, answer keys). Each harness on every benchmark, as the board's main table."""
    per = {}
    for bench, (runs, keys) in medha_runs.items():
        per[bench] = peer_trials(bench)
        per[bench]["MEDHA"] = medha(runs, keys)
    names = set.intersection(*(set(t) for t in per.values()))
    rows = {}
    for h in names:
        everything = [t for bench in per for t in per[bench][h]]
        cost = sum(t["cost"] or 0 for t in everything)
        times = [t["agent_s"] for t in everything if t["agent_s"] is not None]
        tasks = {bench: by_task(per[bench][h]) for bench in per}
        passed = {bench: sum(st.mean(t["pass"] for t in ts) for ts in tasks[bench].values()) for bench in per}
        # hlb/scoring.py macro(): the mean of the benchmarks' rates, its interval from Agresti-Coull variances.
        rate = {bench: passed[bench] / len(tasks[bench]) for bench in per}
        half = 1.96 * math.sqrt(sum((passed[b] + 2) / (len(tasks[b]) + 4) * (1 - (passed[b] + 2) / (len(tasks[b]) + 4))
                                    / (len(tasks[b]) + 4) for b in per)) / len(per)
        macro = st.mean(rate.values())
        rows[h] = {"macro": macro, "ci": (max(0, macro - half), min(1, macro + half)), "rate": rate, "tasks": tasks,
                   "cost": cost / len(everything), "solve": cost / sum(t["pass"] for t in everything),
                   "agent_s": st.mean(times), "model_s": st.mean(t["model_s"] for t in everything if t["model_s"]),
                   "tokens": st.mean(t["tokens"] for t in everything if t["tokens"] is not None),
                   "agent_s_by": {bench: st.mean(t["agent_s"] for t in per[bench][h] if t["agent_s"] is not None)
                                  for bench in per}}

    def tied(h, head):
        # hlb/scoring.py paired_diff(): per-task differences, tasks resampled within each benchmark.
        boot = [0.0] * RESAMPLES
        for bench in per:
            common = sorted(set(rows[h]["tasks"][bench]) & set(rows[head]["tasks"][bench]))
            diff = [st.mean(t["pass"] for t in rows[h]["tasks"][bench][k]) - st.mean(t["pass"] for t in rows[head]["tasks"][bench][k])
                    for k in common]
            for r, d in enumerate(draws(len(common), bench)):
                boot[r] += sum(diff[i] for i in d) / len(d)
        lo, hi = ci95([x / len(per) for x in boot])
        return lo <= 0 <= hi

    order = sorted(names, key=lambda h: -rows[h]["macro"])
    groups = tie_groups(order, tied)
    return rows, groups


def pareto(rows, x, y):
    """Harnesses no other one beats on both: lower x, higher y."""
    return sorted((h for h in rows if not any(rows[o][x] <= rows[h][x] and rows[o][y] >= rows[h][y]
                                              and (rows[o][x], rows[o][y]) != (rows[h][x], rows[h][y]) for o in rows)),
                  key=lambda h: rows[h][x])


def print_leaderboard(args):
    rows, groups = leaderboard({"terminal-bench-2.1": (args.tb21, decided_fails(args.tb21_keys)),
                                "deep-swe": (args.deepswe, decided_fails(args.deepswe_keys))})
    rank = ranks(groups)
    best, cheap = max(r["macro"] for r in rows.values()), min(r["cost"] for r in rows.values())
    index = {h: SCORE_WEIGHT * r["macro"] / best + (100 - SCORE_WEIGHT) * cheap / r["cost"] for h, r in rows.items()}
    frontier = set(pareto(rows, "cost", "macro"))
    print("# The leaderboard's main table: Terminal-Bench 2.1 and DeepSWE v1.1, DeepSeek-V4.1-Flash, high effort")
    table("Macro score (each benchmark weighs the same)",
          ["rank", "harness", "macro", "95% CI", "TB 2.1", "DeepSWE", "tokens/trial", "cost/trial", "cost/solve", "time/trial",
           "overall"],
          [[rank_label(rank[h]), h + (" (Pareto)" if h in frontier else ""), f"{100 * r['macro']:.1f}%",
            f"{100 * r['ci'][0]:.1f}-{100 * r['ci'][1]:.1f}%", f"{100 * r['rate']['terminal-bench-2.1']:.1f}%",
            f"{100 * r['rate']['deep-swe']:.1f}%", f"{r['tokens'] / 1e6:.2f}M", f"${r['cost']:.3f}", f"${r['solve']:.3f}",
            f"{r['agent_s'] / 60:.1f} min", f"{index[h]:.1f}"]
           for g in groups for h in g for r in [rows[h]]])
    print()
    for x in ("cost", "solve", "agent_s"):
        print(f"Pareto frontier, macro against {x}: {' -> '.join(pareto(rows, x, 'macro'))}")
    print("\nOverall here is the index at the board's default weight; its own tie brackets are not computed.")


def table(title, header, lines):
    print(f"\n## {title}\n\n| {' | '.join(header)} |\n|{'|'.join('---' for _ in header)}|")
    for line in lines:
        print(f"| {' | '.join(line)} |")


def rank_label(r):
    return f"={r[0]}" if r[1] else str(r[0])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("runs", nargs="*")
    parser.add_argument("--benchmark", choices=sorted(NAMES), default="terminal-bench-2.1")
    parser.add_argument("--answer-keys")
    parser.add_argument("--tb21", nargs="+")
    parser.add_argument("--tb21-keys")
    parser.add_argument("--deepswe", nargs="+")
    parser.add_argument("--deepswe-keys")
    args = parser.parse_args()
    if args.tb21 or args.deepswe:
        if not (args.tb21 and args.deepswe and args.tb21_keys and args.deepswe_keys):
            parser.error("the main table needs --tb21, --tb21-keys, --deepswe and --deepswe-keys")
        return print_leaderboard(args)
    if not args.runs:
        parser.error("give a run, or the main table's --tb21 and --deepswe runs")
    global BENCH
    BENCH = args.benchmark
    answer_keys = decided_fails(args.answer_keys) if args.answer_keys else set()
    trials = peer_trials()
    trials["MEDHA"] = medha(args.runs, answer_keys)
    tasks_of = {h: by_task(ts) for h, ts in trials.items()}
    s = {h: summary(ts) for h, ts in trials.items()}
    n_tasks = max(v["tasks"] for v in s.values())
    # Ranked only with three scored attempts on every task, as each leaderboard harness has.
    complete = [h for h in s if s[h]["tasks"] == n_tasks and all(len(v) >= 3 for v in tasks_of[h].values())]
    print(f"# {NAMES[BENCH]}, DeepSeek-V4.1-Flash, high effort: {n_tasks} tasks")
    if "MEDHA" not in complete:
        short = sum(len(v) < 3 for v in tasks_of["MEDHA"].values()) + n_tasks - s["MEDHA"]["tasks"]
        print(f"\nMedha has {short} of {n_tasks} tasks without three scored attempts: shown, but not ranked.")

    order = sorted(complete, key=lambda h: -s[h]["score"])
    perf_groups = score_ties(order, tasks_of)
    perf = ranks(perf_groups)
    # Listed group by group, as the board lists them; a harness short of tasks goes last, unranked.
    listed = [h for g in perf_groups for h in g] + [h for h in s if h not in complete]
    table("Performance (tasks solved, mean of attempts)", ["rank", "harness", "score", "tasks", "trials"],
          [[rank_label(perf[h]) if h in perf else "-", h, f"{100 * s[h]['score']:.1f}%", str(s[h]["tasks"]), str(s[h]["trials"])]
           for h in listed])

    point, ov_order, ov_groups = overall(complete, tasks_of)
    ov = ranks(ov_groups)
    table(f"Overall (score {SCORE_WEIGHT}%, cost {100 - SCORE_WEIGHT}%)", ["rank", "harness", "index"],
          [[rank_label(ov[h]), h, f"{point[h]:.1f}"] for g in ov_groups for h in g])

    table("Cost, tokens and latency per scored trial", ["harness", "cost", "tokens", "cache hit", "model s", "agent s"],
          [[h, f"${s[h]['cost']:.3f}", f"{s[h]['tokens']:,.0f}", f"{100 * s[h]['cache']:.1f}%", f"{s[h]['model_s']:.0f}",
            f"{s[h]['agent_s']:.0f}"] for h in sorted(s, key=lambda h: s[h]["agent_s"] or 9e9)])

    table("Reliability (tasks with three attempts)", ["harness", "all 3", "average", "at least 1 of 3"],
          [[h, *(f"{100 * s[h][k]:.1f}%" if s[h][k] is not None else "-" for k in ("all3", "mean3", "any3"))]
           for h in sorted(s, key=lambda h: -(s[h]["mean3"] or 0))])
    print("\nMedha's latency was measured on Sarvam's inference servers, the peers' on the leaderboard's providers.")


if __name__ == "__main__":
    main()
