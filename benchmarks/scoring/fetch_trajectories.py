"""Download the board's trials.csv, then peer trajectory.json files (same model, same effort) for a suite's tasks.

Usage: python scoring/fetch_trajectories.py [suite] [--refresh]   (suite from configs/suites.toml)
"""
import csv, gzip, os, sys, tomllib, urllib.request

from board import BUCKET, TRIALS

HERE = os.path.dirname(os.path.abspath(__file__))
SUITES = os.path.join(HERE, "..", "configs", "suites.toml")
# A suite's dataset folder, and the benchmark name the board gives it.
BENCHMARKS = {"vendor/terminal-bench-2-1": "terminal-bench-2.1", "vendor/deep-swe": "deep-swe"}

args = [a for a in sys.argv[1:] if not a.startswith("--")]
suite = tomllib.load(open(SUITES, "rb"))["suites"][args[0] if args else "terminal-2-1-full-modal"]
benchmark, tasks = BENCHMARKS[suite["path"]], set(suite.get("task_names") or [])  # no names: every task

trials = os.path.join(HERE, "trials.csv")
if "--refresh" in sys.argv or not os.path.exists(trials):
    with urllib.request.urlopen(TRIALS, timeout=300) as response:
        open(trials, "wb").write(gzip.decompress(response.read()))
    print("trials.csv from", TRIALS)

for r in csv.DictReader(open(trials)):
    if not (r["model"].lower().endswith("deepseek-v4.1-flash") and r["effort"] == "high"
            and r["benchmark"] == benchmark and (not tasks or r["task"] in tasks) and r["verdict"] in ("pass", "fail")):
        continue
    out = os.path.join(HERE, "trajectories", r["harness"], r["trial_path"].rstrip("/").split("/")[-1] + ".json")
    if os.path.exists(out):
        continue
    os.makedirs(os.path.dirname(out), exist_ok=True)
    try:
        with urllib.request.urlopen(BUCKET + r["trial_path"] + "agent/trajectory.json", timeout=60) as response:
            data = response.read()
        open(out, "wb").write(data)
    except Exception as error:
        print("missing", r["harness"], r["trial_path"], error)
print("done")
