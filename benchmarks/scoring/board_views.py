"""The leaderboard's views for Terminal-Bench 2.1 alone, with Medha as one more harness.

Performance, cost, tokens, latency, reliability and the Overall index, with the formulas of hlb/scoring.py:
a task scores the mean of its scored attempts and a harness the mean over tasks; cost, tokens and time are per
scored trial at the board's one price; ties come from a paired bootstrap over tasks (2,000 draws, the board's
seed, though not necessarily its task order, so a tie group may differ slightly); Overall is 70% score against
the best and 30% cheapness against the cheapest.

    python scoring/board_views.py <run> [--answer-keys FILE]

FILE is the answer-keys file, written by hand after reading every pass scan_medha.py flagged: a JSON list with one
{"trial", "step", "reason"} per pass that had access to the answer. Those trials count as fails.
"""
import argparse, collections, csv, json, os, random, statistics as st, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from stage_report import medha_trials  # noqa: E402  Medha's trials, outcome and usage, as stage_report reads them

BENCH = "terminal-bench-2.1"
RESAMPLES, SEED = 2000, 20261020  # hlb/scoring.py BOOTSTRAP_RESAMPLES, BOOTSTRAP_SEED
SCORE_WEIGHT = 70  # hlb/scoring.py OVERALL_DEFAULT_WEIGHT


def peer_trials():
    rows = collections.defaultdict(list)
    for r in csv.DictReader(open(os.path.join(HERE, "trials.csv"))):
        if (r["benchmark"] == BENCH and r["effort"] == "high" and r["model"].lower().endswith("deepseek-v4.1-flash")
                and r["verdict"] in ("pass", "fail")):
            num = lambda k: float(r[k]) if r[k] else None
            rows[r["harness"]].append({"task": r["task"], "attempt": r["attempt"], "pass": r["verdict"] == "pass",
                                       "cost": num("cost_usd"), "tokens": num("tokens"), "model_s": num("model_s"),
                                       "agent_s": num("agent_s")})
    return rows


def medha(runs, answer_keys):
    rows = []
    for r in medha_trials(runs):
        if r["outcome"] not in ("pass", "fail"):
            continue
        rows.append({"task": r["task"], "attempt": r["trial"], "pass": r["outcome"] == "pass" and r["trial"] not in answer_keys,
                     "cost": r.get("cost"), "tokens": (r.get("inp") or 0) + (r.get("out") or 0),
                     "model_s": r.get("model_s"), "agent_s": r.get("agent_s")})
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
        "all3": st.mean(all(t["pass"] for t in ts) for ts in three) if three else None,
        "mean3": st.mean(st.mean(t["pass"] for t in ts) for ts in three) if three else None,
        "any3": st.mean(any(t["pass"] for t in ts) for ts in three) if three else None,
    }


def draws(n):
    rng = random.Random(f"{SEED}:{BENCH}:{n}")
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


def table(title, header, lines):
    print(f"\n## {title}\n\n| {' | '.join(header)} |\n|{'|'.join('---' for _ in header)}|")
    for line in lines:
        print(f"| {' | '.join(line)} |")


def rank_label(r):
    return f"={r[0]}" if r[1] else str(r[0])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("runs", nargs="+")
    parser.add_argument("--answer-keys")
    args = parser.parse_args()
    answer_keys = decided_fails(args.answer_keys) if args.answer_keys else set()
    trials = peer_trials()
    trials["MEDHA"] = medha(args.runs, answer_keys)
    tasks_of = {h: by_task(ts) for h, ts in trials.items()}
    s = {h: summary(ts) for h, ts in trials.items()}
    n_tasks = max(v["tasks"] for v in s.values())
    # Ranked only with three scored attempts on every task, as each leaderboard harness has.
    complete = [h for h in s if s[h]["tasks"] == n_tasks and all(len(v) >= 3 for v in tasks_of[h].values())]
    print(f"# Terminal-Bench 2.1, DeepSeek-V4.1-Flash, high effort: {n_tasks} tasks")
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

    table("Cost, tokens and latency per scored trial", ["harness", "cost", "tokens", "model s", "agent s"],
          [[h, f"${s[h]['cost']:.3f}", f"{s[h]['tokens']:,.0f}", f"{s[h]['model_s']:.0f}", f"{s[h]['agent_s']:.0f}"]
           for h in sorted(s, key=lambda h: s[h]["cost"] or 9)])

    table("Reliability (tasks with three attempts)", ["harness", "all 3", "average", "at least 1 of 3"],
          [[h, *(f"{100 * s[h][k]:.1f}%" if s[h][k] is not None else "-" for k in ("all3", "mean3", "any3"))]
           for h in sorted(s, key=lambda h: -(s[h]["mean3"] or 0))])
    print("\nMedha's latency was measured on Sarvam's inference servers, the peers' on the leaderboard's providers.")


if __name__ == "__main__":
    main()
