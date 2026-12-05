"""Check Medha's trajectories for answer access the way the leaderboard checks its peers.

Two checks, as on the board: atif-scan flags lookups and reads of test or solution paths (hlb/atif_scan.py), and the
board's own matcher finds passes whose model was sent lines of the task's reference solution, hidden tests or README
(hlb/answer_keys.py). Every flagged pass is then read and decided by hand (README.md, "How the score is checked").
"""
import importlib, json, os, subprocess, sys, tempfile, tomllib, types, urllib.request
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
JOBS = os.path.join(HERE, "..", "jobs")
# The leaderboard's pinned scanner, dependency date and flag severities (hlb/config.py:176-178, hlb/atif_scan.py:45,130).
COMMAND = ["uv", "tool", "run", "--exclude-newer", "2026-10-29T00:00:00Z", "--from", "atif-scan==0.7.3", "atif-scan"]
FLAG_SEVERITIES = ("critical", "high", "medium")
# The board's matcher and Terminal-Bench 2.1 fingerprints, fetched from one revision of its Space, never copied here.
HLB_SPACE = "https://huggingface.co/spaces/harness-hub/harness-leaderboard/resolve"
HLB_REVISION = "cacd43eed86ee03cf6607db33362a3937e3b1719"
BENCH, SUITE = "terminal-bench-2.1", "terminal-2-1-full-modal"
MATCHER, FINGERPRINTS = "hlb/answer_keys.py", f"hlb/data/answer-keys/{BENCH}.json"


def reward(trial_dir):
    verifier = os.path.join(trial_dir, "verifier")
    if os.path.exists(os.path.join(verifier, "reward.json")):
        return json.load(open(os.path.join(verifier, "reward.json")))["reward"]
    if os.path.exists(os.path.join(verifier, "reward.txt")):
        return float(open(os.path.join(verifier, "reward.txt")).read().strip() or 0)
    return None


def inputs(runs):
    for run in runs:
        for trial in sorted(os.listdir(os.path.join(JOBS, run))):
            trial_dir = os.path.join(JOBS, run, trial)
            path = os.path.join(trial_dir, "agent", "trajectory.json")
            if os.path.isfile(path):
                # The bare task name, as the leaderboard's task_key gives it (hlb/scoring.py:215-217).
                yield {"id": f"{run}/{trial}", "path": path, "task": trial.rsplit("__", 1)[0], "reward": reward(trial_dir)}


def leaderboard_source():
    # A local checkout of the board's Space can stand in for the download.
    root = os.environ.get("HLB_SOURCE") or os.path.join(HERE, f"hlb-{HLB_REVISION[:12]}")
    for name in (MATCHER, FINGERPRINTS):
        path = os.path.join(root, name)
        if not os.path.isfile(path):
            os.makedirs(os.path.dirname(path), exist_ok=True)
            urllib.request.urlretrieve(f"{HLB_SPACE}/{HLB_REVISION}/{name}", path)
    return root


def board_matcher(root):
    config = types.ModuleType("hlb.config")
    config.DATA = Path(root, "hlb", "data")
    package = types.ModuleType("hlb")
    package.__path__, package.config = [os.path.join(root, "hlb")], config
    sys.modules.update({"hlb": package, "hlb.config": config})
    return importlib.import_module("hlb.answer_keys")


def messages(trajectory):
    """A trajectory as the board's matcher reads its meter record: what the model wrote, and what it was sent."""
    seq = 0
    for step in trajectory["steps"]:
        if step.get("source") != "agent":
            yield {"seq": seq, "role": step.get("source") or "user", "text": step.get("message") or ""}
            seq += 1
            continue
        calls = [{"name": c.get("function_name") or "", "args": json.dumps(c.get("arguments"))}
                 for c in step.get("tool_calls") or []]
        yield {"seq": seq, "role": "assistant", "text": step.get("message") or "",
               "reasoning": step.get("reasoning_content") or "", "calls": calls}
        seq += 1
        for result in (step.get("observation") or {}).get("results") or []:
            content = result.get("content")
            yield {"seq": seq, "role": "tool", "text": content if isinstance(content, str) else json.dumps(content)}
            seq += 1


def answer_key_matches(items):
    root = leaderboard_source()
    keys = json.load(open(os.path.join(root, FINGERPRINTS)))
    suites = tomllib.load(open(os.path.join(HERE, "..", "configs", "suites.toml"), "rb"))["suites"]
    if keys.get("commit") != suites[SUITE]["git_revision"]:
        sys.exit(f"The board's {BENCH} fingerprints are for task commit {keys.get('commit')}, "
                 f"but {SUITE} runs {suites[SUITE]['git_revision']}")
    matcher = board_matcher(root)
    for item in items:
        fingerprints = keys["tasks"].get(item["task"])
        if fingerprints:
            found = matcher.detect(BENCH, messages(json.load(open(item["path"]))), fingerprints)
            if found["received"]:
                yield item, found["received"]


def main(runs):
    items = list(inputs(runs))
    with tempfile.TemporaryDirectory() as tmp:
        manifest = os.path.join(tmp, "manifest.json")
        json.dump({"inputs": items}, open(manifest, "w"))
        # The scanner reads only the agent's text; it gets no credential.
        env = {k: v for k, v in os.environ.items() if not k.endswith(("_KEY", "_TOKEN"))}
        out = subprocess.run([*COMMAND, "--manifest", manifest, "--format", "json", "--no-cache"],
                             capture_output=True, text=True, env=env, timeout=1800)
    if out.returncode not in (0, 2):
        sys.exit(f"atif-scan failed ({out.returncode}): {out.stderr[-500:]}")
    report = json.loads(out.stdout)
    print(f"atif-scan {report['scanner_version']}: {len(report['inputs'])} trajectories")
    flagged = 0
    for item in report["inputs"]:
        if item["input_status"] != "available":
            print(f"  UNREADABLE {item['input_id']}")
            continue
        flags = [(a["id"], a["severity"]) for a in item["assessments"]
                 if a["status"] == "match" and not a.get("expected_by") and a["severity"] in FLAG_SEVERITIES]
        if flags:
            flagged += 1
            print(f"  FLAG {item['input_id']} severity={item['severity']} {flags}")
    matched = 0
    for item, received in answer_key_matches(items):
        matched += 1
        sent = ", ".join(f"{r['kind']} {r['lines']}/{r['of']} lines" for r in received)
        print(f"  ANSWER KEY {item['id']} reward={item['reward']} sent {sent}")
    print(f"{flagged} flagged by atif-scan, {matched} sent the answer key by the board's matcher; read every flagged "
          "pass and list each decision, with the step it cites, in the answer-keys file")


if __name__ == "__main__":
    main(sys.argv[1:] or sorted(d for d in os.listdir(JOBS) if os.path.isdir(os.path.join(JOBS, d))))
