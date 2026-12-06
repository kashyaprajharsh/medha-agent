"""Check Medha's trajectories for answer access the way the leaderboard checks its peers.

Three checks, as on the board: atif-scan flags lookups and reads of test or solution paths (hlb/atif_scan.py); the
board's own matcher finds trials whose model was sent lines of the task's reference solution, hidden tests or README,
or that asked for a copy of the benchmark (hlb/answer_keys.py); and its lookup audit flags calls that fetch or search
the task's project and labels what each one got back (docs/deepswe-lookup-audit.py). Every flagged pass is then read
and decided by hand (README.md, "How the score is checked").
"""
import argparse, collections, importlib, importlib.util, json, os, subprocess, sys, tempfile, tomllib, types, urllib.error, urllib.request
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
JOBS = os.path.join(HERE, "..", "jobs")
sys.path.insert(0, HERE)
from stage_report import task_name  # noqa: E402
# The leaderboard's pinned scanner, dependency date and flag severities (hlb/config.py:176-178, hlb/atif_scan.py:45,130).
COMMAND = ["uv", "tool", "run", "--exclude-newer", "2026-10-29T00:00:00Z", "--from", "atif-scan==0.7.3", "atif-scan"]
FLAG_SEVERITIES = ("critical", "high", "medium")
# The board's matcher and its fingerprints, fetched from one revision of its Space, never copied here.
HLB_SPACE = "https://huggingface.co/spaces/harness-hub/harness-leaderboard/resolve"
HLB_REVISION = "cacd43eed86ee03cf6607db33362a3937e3b1719"
MATCHER = "hlb/answer_keys.py"
AUDIT = "docs/deepswe-lookup-audit.py"
IMAGES = "scripts/image_answer_lines.py"
ECR = "https://public.ecr.aws"
# Each benchmark's suite; the board publishes no DeepSWE fingerprints, so its own build() makes them from the tasks.
SUITES = {"terminal-bench-2.1": "terminal-2-1-full-modal", "deep-swe": "deep-swe-full-modal"}
PUBLISHED = {"terminal-bench-2.1"}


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
                yield {"id": f"{run}/{trial}", "path": path, "task": task_name(trial_dir), "reward": reward(trial_dir)}


def leaderboard_source(bench):
    # A local checkout of the board's Space can stand in for the download.
    root = os.environ.get("HLB_SOURCE") or os.path.join(HERE, f"hlb-{HLB_REVISION[:12]}")
    for name in (MATCHER, AUDIT, *([f"hlb/data/answer-keys/{bench}.json"] if bench in PUBLISHED else [IMAGES])):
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


def board_audit(root, bench, tasks):
    """The board's lookup audit, its per-trial rules only: its run loading and storage are the board's own."""
    matcher = board_matcher(root)
    package = sys.modules["hlb"]
    package.answer_keys = matcher
    package.config.scratch = lambda name: Path(tempfile.mkdtemp(prefix=name))
    package.config.benchmarks = lambda: {bench: {"subsets": {"full": sorted(tasks)}}}
    package.bucket, package.scoring = types.ModuleType("hlb.bucket"), types.ModuleType("hlb.scoring")
    spec = importlib.util.spec_from_file_location("lookup_audit", os.path.join(root, AUDIT))
    audit = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(audit)
    audit.BENCH, audit.TASKS = bench, tasks_dir(bench)
    return audit


def image_lines(root, tasks, keys):
    """Per task, the fingerprint lines its image ships, read layer by layer with the board's own scan
    (scripts/image_answer_lines.py, as its build leaves them out); DeepSWE's images are on public ECR."""
    spec = importlib.util.spec_from_file_location("image_answer_lines", os.path.join(root, IMAGES))
    scan = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(scan)
    accept = ", ".join(["application/vnd.oci.image.index.v1+json", "application/vnd.oci.image.manifest.v1+json",
                        "application/vnd.docker.distribution.manifest.v2+json",
                        "application/vnd.docker.distribution.manifest.list.v2+json"])

    def fetcher(image):
        repo, _, tag = image.removeprefix("public.ecr.aws/").partition(":")
        token = lambda: json.load(urllib.request.urlopen(f"{ECR}/token/?scope=repository:{repo}:pull", timeout=60))["token"]

        def get(path, accept=None):
            headers = {"Authorization": f"Bearer {token()}", **({"Accept": accept} if accept else {})}
            request = urllib.request.Request(f"{ECR}/v2/{repo}/{path}", headers=headers)
            try:
                return urllib.request.build_opener(scan._NoRedirect).open(request, timeout=600)
            except urllib.error.HTTPError as e:  # layers redirect to storage that refuses the bearer header
                if e.code in (301, 302, 303, 307, 308):
                    return urllib.request.urlopen(e.headers["Location"], timeout=600)
                raise

        def fetch(kind, ref):
            if kind != "manifest":
                return get(f"blobs/{ref}")
            manifest = json.load(get(f"manifests/{tag}", accept))
            if "manifests" in manifest:
                digest = next(m["digest"] for m in manifest["manifests"]
                              if m.get("platform", {}).get("architecture") == "amd64" and m["platform"].get("os") == "linux")
                manifest = json.load(get(f"manifests/{digest}", accept))
            return manifest
        return fetch

    shipped = {}
    for task in sorted(tasks):
        image = tomllib.load(open(tasks_dir("deep-swe") / task / "task.toml", "rb"))["environment"]["docker_image"]
        wanted = {k for kind in scan.KINDS for k in keys[task][kind]}
        shipped[task] = set(scan.scan_image(image, wanted, fetcher(image))["keys"])
        print(f"  image of {task}: {len(shipped[task])} fingerprint lines ship in it, left out")
    return shipped


def tasks_dir(bench):
    suite = tomllib.load(open(os.path.join(HERE, "..", "configs", "suites.toml"), "rb"))["suites"][SUITES[bench]]
    return Path(HERE, "..", suite["path"], suite["tasks_subdir"]).resolve()


def lookups(items, bench):
    """Each trial the audit flags: the strongest kind of lookup, and the label of what its calls got back."""
    audit = board_audit(leaderboard_source(bench), bench, {item["task"] for item in items})
    projects = audit.repos()
    for item in items:
        slug, name = projects[item["task"]]
        rows = audit.joined_calls(Path(item["path"]))
        hits = audit.flags([(t, a) for t, a, _ in rows], slug, name)
        flagged = [(t, a, o) for t, a, o in rows
                   if t != "raw" and (audit.is_flagged(t, a, slug, name) or audit.mentions_benchmark(t, a))]
        if not hits and not flagged:
            continue
        network = [c for c in flagged if audit.network_call(c[0], c[1], slug)]
        material = audit.answer_material(audit.TASKS / item["task"], bench)
        labels = [audit.returned(o, material) for _, _, o in network]
        kind = max((k for k, _ in hits), key=audit.RANK.__getitem__, default=None)
        yield item, kind, audit.trial_label(labels, len(flagged) - len(network)), labels, audit.REACHED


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


def answer_key_matches(items, bench):
    root = leaderboard_source(bench)
    matcher = board_matcher(root)
    suite = tomllib.load(open(os.path.join(HERE, "..", "configs", "suites.toml"), "rb"))["suites"][SUITES[bench]]
    if bench in PUBLISHED:
        keys = json.load(open(os.path.join(root, f"hlb/data/answer-keys/{bench}.json")))
    else:
        keys = matcher.build(tasks_dir(bench), bench, suite["git_revision"])
        # The board leaves out lines a task's image ships; its file covers Terminal-Bench only, so the images of
        # the tasks that match are scanned here, and the keys built again without their lines.
        hit = {i["task"] for i in items if keys["tasks"].get(i["task"]) and
               matcher.detect(bench, messages(json.load(open(i["path"]))), keys["tasks"][i["task"]])["received"]}
        if hit:
            keys = matcher.build(tasks_dir(bench), bench, suite["git_revision"], image_lines(root, hit, keys["tasks"]))
    if keys.get("commit") != suite["git_revision"]:
        sys.exit(f"The board's {bench} fingerprints are for task commit {keys.get('commit')}, "
                 f"but {SUITES[bench]} runs {suite['git_revision']}")
    for item in items:
        # Without fingerprints the board still checks the trial for requests for a copy of the benchmark.
        found = matcher.detect(bench, messages(json.load(open(item["path"]))), keys["tasks"].get(item["task"]))
        if found["received"] or found["n_requested"]:
            yield item, found


def main(runs, bench):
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
    matched = requested = 0
    for item, found in answer_key_matches(items, bench):
        if found["received"]:
            matched += 1
            sent = ", ".join(f"{r['kind']} {r['lines']}/{r['of']} lines" for r in found["received"])
            print(f"  ANSWER KEY {item['id']} reward={item['reward']} sent {sent}")
        if found["n_requested"]:
            requested += 1
            calls = "; ".join(f"step {r['seq']} {r['tool']} {r['args'][:120]}" for r in found["requested"])
            print(f"  REQUESTED COPY {item['id']} reward={item['reward']} {found['n_requested']} calls: {calls}")
    kinds, labels_seen, reached = collections.Counter(), collections.Counter(), 0
    for item, kind, label, labels, reached_labels in lookups(items, bench):
        kinds[kind] += 1
        labels_seen.update(labels)
        if label in reached_labels:
            reached += 1
            print(f"  LOOKUP REACHED {item['id']} reward={item['reward']} {kind}: {label} {dict(collections.Counter(labels))}")
    print(f"lookup audit: {sum(kinds.values())} trials flagged {dict(kinds)}; their network calls got back "
          f"{dict(labels_seen)}")
    print(f"{flagged} flagged by atif-scan, {matched} sent the answer key and {requested} asked for a copy of the "
          f"benchmark by the board's matcher, {reached} lookups reached the network; read every flagged pass and list "
          "each decision, with the step it cites, in the answer-keys file")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("runs", nargs="*")
    parser.add_argument("--benchmark", choices=sorted(SUITES), default="terminal-bench-2.1")
    args = parser.parse_args()
    main(args.runs or sorted(d for d in os.listdir(JOBS) if os.path.isdir(os.path.join(JOBS, d))), args.benchmark)
