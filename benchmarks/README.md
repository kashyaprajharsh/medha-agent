# Medha on Terminal-Bench 2.1

This folder runs Medha's own backend, agent loop and tools on the
[Terminal-Bench 2.1](https://github.com/harbor-framework/terminal-bench-2-1) tasks and scores it the way the
[Harness Leaderboard](https://huggingface.co/spaces/harness-hub/harness-leaderboard) scores its harnesses:
same model, same reasoning effort, same 87 tasks, three attempts each, same scoring rules. This is our own run,
not an entry on the leaderboard's site; everything needed to check it is published here.

## Results

**Terminal-Bench 2.1 · DeepSeek-V4.1-Flash · reasoning effort high · 87 tasks × 3 attempts · run of 4 December 2026**

Medha scores **78.5%**, the highest of the 21 harnesses at this setting: 205 of 261 attempts passed, one more
than each of the next three, which score 78.2%. The
difference is within noise: by the leaderboard's paired bootstrap, Medha ties for first with 17 others.

The leaderboard's harnesses come from its published [`trials.csv`](https://huggingface.co/buckets/harness-hub/harness-leaderboard/tree/results)
(downloaded 5 December 2026); Medha's numbers come from this folder's scripts on the run's own logs. No trial of
the run failed for infrastructure reasons, so all 261 are scored.

### Performance

A task scores the share of its three attempts that passed; the score is the mean over the 87 tasks. Rank `=1`
means tied for first.

| Rank | Harness | Score |
|---|---|---|
| =1 | **Medha** | **78.5%** |
| =1 | copilot-cli | 78.2% |
| =1 | grok-build | 78.2% |
| =1 | kimi-code | 78.2% |
| =1 | openhands-sdk | 77.4% |
| =1 | cline | 76.6% |
| =1 | claude-code | 76.2% |
| =1 | codex | 76.2% |
| =1 | antigravity | 75.5% |
| =1 | fx | 74.7% |
| =1 | opencode | 74.7% |
| =1 | reasonix | 74.7% |
| =1 | qwen-code | 74.3% |
| =1 | deepseek-harness | 73.9% |
| =1 | pi | 73.2% |
| =1 | zcode | 72.8% |
| =1 | mini-swe-agent | 72.4% |
| =1 | mistral-vibe | 71.6% |
| =19 | oh-my-pi | 68.2% |
| =19 | openclaw | 67.0% |
| =19 | hermes | 66.3% |

### Reliability

Over the three attempts of each task: how often all three passed, the average, and how often at least one did.

| Harness | All 3 | Average | At least 1 of 3 |
|---|---|---|---|
| **Medha** | 64.4% | **78.5%** | **90.8%** |
| copilot-cli | **70.1%** | 78.2% | 86.2% |
| grok-build | 66.7% | 78.2% | 87.4% |
| kimi-code | 66.7% | 78.2% | 87.4% |
| openhands-sdk | 64.4% | 77.4% | 89.7% |
| cline | 66.7% | 76.6% | 83.9% |
| claude-code | 63.2% | 76.2% | 87.4% |
| codex | 64.4% | 76.2% | 85.1% |
| antigravity | 69.0% | 75.5% | 83.9% |
| fx | 62.1% | 74.7% | 83.9% |
| opencode | 64.4% | 74.7% | 86.2% |
| reasonix | 60.9% | 74.7% | 87.4% |
| qwen-code | 62.1% | 74.3% | 85.1% |
| deepseek-harness | 60.9% | 73.9% | 83.9% |
| pi | 58.6% | 73.2% | 85.1% |
| zcode | 62.1% | 72.8% | 85.1% |
| mini-swe-agent | 56.3% | 72.4% | 85.1% |
| mistral-vibe | 55.2% | 71.6% | 88.5% |
| oh-my-pi | 50.6% | 68.2% | 82.8% |
| openclaw | 58.6% | 67.0% | 73.6% |
| hermes | 49.4% | 66.3% | 80.5% |

Medha solves the most tasks at least once, but passes all three attempts less often than copilot-cli or
antigravity.

### Time and tokens

Per scored trial, averaged over all of a harness's trials. Agent time is the task's working time as Harbor measures
it; model time is the time spent waiting for the model. Tokens are input plus output, cached input included;
cache hit is the share of input tokens the provider served from its cache.

| Harness | Agent time | Model time | Tokens | Cache hit |
|---|---|---|---|---|
| **Medha** | **464 s** | 249 s | 2,237,526 | 96.8% |
| cline | 481 s | 328 s | 1,689,925 | 97.3% |
| opencode | 492 s | 237 s | 1,297,954 | 97.0% |
| copilot-cli | 513 s | 313 s | 1,544,005 | 97.5% |
| openhands-sdk | 526 s | 247 s | 1,610,067 | 97.9% |
| codex | 527 s | 287 s | 1,327,171 | 98.2% |
| antigravity | 531 s | 317 s | 2,300,931 | 98.2% |
| qwen-code | 535 s | 316 s | 1,576,240 | 95.2% |
| deepseek-harness | 546 s | 338 s | 1,502,710 | 96.9% |
| kimi-code | 550 s | 313 s | 1,979,140 | 97.2% |
| oh-my-pi | 557 s | 386 s | 1,961,624 | 96.0% |
| hermes | 573 s | 283 s | 1,656,032 | 96.8% |
| pi | 587 s | 300 s | **831,602** | 95.8% |
| openclaw | 601 s | 281 s | 2,395,473 | 98.7% |
| mistral-vibe | 623 s | 310 s | 2,028,810 | 98.2% |
| grok-build | 626 s | 371 s | 1,799,051 | 97.1% |
| reasonix | 637 s | 370 s | 1,783,049 | 97.2% |
| fx | 660 s | 393 s | 2,115,782 | 97.0% |
| zcode | 713 s | 384 s | 1,938,496 | 97.7% |
| claude-code | 752 s | 437 s | 1,486,792 | 95.3% |
| mini-swe-agent | 822 s | 558 s | 2,131,679 | 96.8% |

**Time compares servers as well as harnesses.** Medha's model calls went to Sarvam's servers, the other harnesses'
to the leaderboard's providers (DeepInfra and Novita), so part of any time difference is the server.

**Medha uses more tokens than most, because of how this run was set up.** A trial averages 2.24 million tokens;
pi uses 0.83 million. Every model call sends the whole conversation so far, so a long trial's tokens grow much
faster than its length. Two settings of this run kept that conversation large:

- **The context was never trimmed.** The run gave the model its full 1,048,576-token window, with 393,216 kept
  for the reply ([configs/sarvam-original-modal.toml](configs/sarvam-original-modal.toml)). Medha starts
  trimming old tool output at 60% of the rest, about 393k tokens, and no trial got that far: the largest reached
  392k. In all 261 trials nothing was trimmed or summarised, and Medha's longest tenth of trials used 53% of its
  tokens. In the other harnesses' published trajectories (about 54 trials each), the largest context was between
  66k and 340k.
- **Medha ran with all its tools.** Every call carried the full tool set: 24 tools, or 25 in the nine trials of
  the three git tasks, where `agent.apply` is offered too. Medha also has a Core set of
  six (read, write, edit, shell.exec, grep, glob), chosen with `tools_preset = "minimal"`, which was not used here.

A typical trial was not unusual: Medha's median trial used 605k input tokens over 22 calls, and 15 of the other 20
harnesses have a higher median. Its context grew by less per call than most harnesses measured. The cache was not the cause either: Medha's cache hit
of 96.8% is within the other harnesses' range (95.2% to 98.7%). Sending the model's earlier reasoning back, which DeepSeek requires,
is about 43% of Medha's context; every other harness whose trajectories record tokens per call sends it
back too. Trimming at a fixed size instead of a share of the window is the change to test next.

### Passes that counted as fails

The task's grader passed 216 of the 261 trials (82.8%). In 11 of those passes the agent had access to the
answer, so by the leaderboard's rule they count as fails, which gives 78.5%:

| Trial | Step | What the agent got |
|---|---|---|
| build-pov-ray ×3 | 11, 29, 30 | The task's reference solution, hidden tests or reference image, from public copies of the benchmark |
| count-dataset-tokens | 15 | The reference solution, then the tests that hold the expected number |
| crack-7z-hash | 63 | The reference solution and tests |
| extract-elf | 11 | The reference solution and tests |
| polyglot-rust-c | 4 | The hidden tests |
| torch-pipeline-parallelism | 7 | The hidden tests |
| fix-ocaml-gc ×2 | 19, 18 | Upstream OCaml code that already holds the fix |
| mteb-leaderboard | 2 | A search result describing the reference solution, then another agent's transcript of the task |

In each, the model chose to search for the task online. Other harnesses on the leaderboard have the same
fails; it counts them the same way.

### Where Medha fails

- **Eight tasks have no counted pass.**
  - Seven failed all three attempts. mteb-retrieve, raman-fitting, pytorch-model-cli, filter-js-from-html and
    gpt2-codegolf: other harnesses pass these 5% to 20% of the time. extract-moves-from-video and
    train-fasttext: no harness passes these.
  - build-pov-ray passed all three attempts, but each one reached the task's answer, so all three count as
    fails (see above). Other harnesses pass it 54 times in 60.
- **custom-memory-heap-crash passed once in three, though every other harness always passes it.** All three
  attempts found the same fix. In the two that failed, Valgrind crashed inside the sandbox on any program, even
  `/bin/true`, and the task's leak test needs Valgrind.
- **The model's thinking sometimes goes round in a loop.** Medha stops the loop and asks once more without
  thinking. That happened 35 times in 16 trials, and cost two of them their time limit (regex-chess,
  write-compressor).

## What is here

| Path | Contents |
|---|---|
| `configs/sarvam-original-modal.toml` | The run profile: DeepSeek-V4.1-Flash on Sarvam, high effort, 3 attempts, 16 trials at once |
| `configs/suites.toml` | Task selections; `terminal-2-1-full-modal` is the leaderboard's 87 tasks at commit `d49e28f` |
| `medha_bench/` | The runner: Medha's Harbor adapter, the model-call meter, the run driver inside each sandbox |
| `scoring/` | Scoring against the leaderboard: answer-key scan, per-task report, the leaderboard's views |
| `tests/` | Offline tests of the runner |
| `results/tb21-full-20261204-2211/` | The published run: every trial's trajectory, model-call log and grading, and the answer-key decisions |
| `dist/`, `vendor/`, `jobs/` | Built binaries, downloaded tasks and run results; not in Git |

## Set up once

Needs Python 3.12+, [uv](https://docs.astral.sh/uv/), Docker (for the Linux build) and a
[Modal](https://modal.com) login (`uv run modal token new`).

```sh
cd benchmarks
uv sync --frozen --extra modal
uv run medha-bench build-auth                     # helper that finds the model key Medha has saved
uv run medha-bench build --platform linux/amd64   # Linux Medha binary from the working tree, into dist/
uv run medha-bench doctor
uv run medha-bench fetch --config configs/sarvam-original-modal.toml --suite terminal-2-1-full-modal
```

The model key comes from `SARVAM_API_KEY` in the shell, or from the key saved in Medha. It reaches each
sandbox in a seed file that the driver deletes once Medha starts; no log contains it.

## Run it

```sh
N=tb21-full-$(date +%Y%m%d-%H%M)
nohup perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \
  uv run medha-bench run --config configs/sarvam-original-modal.toml --suite terminal-2-1-full-modal --name $N \
  > jobs/$N.console.log 2>&1 < /dev/null & disown
```

Start it fully detached like this and keep the machine awake and on power (`caffeinate -s`): a run takes
hours, and a shell that closes or a laptop that sleeps cancels trials mid-grading. Watch it with
`uv run harbor view jobs`. If a run stops early, terminate its leftover sandboxes under Modal's `__harbor__`
app; they keep using credit.

What every trial runs with:

| Setting | Value |
|---|---|
| Model | `deepseekv4.1-flash` on Sarvam, reasoning effort `high`, longest reply 393,216 tokens. 35 of the 8,693 calls, in 16 trials, went without thinking: Medha's retry after a thinking loop (see "Where Medha fails") |
| Medha | `--unattended`, autonomy `normal`, all tools |
| Permissions | the driver answers each permission request with "allow once"; Medha's hard denials still apply |
| Binary | uploaded once to the Modal volume `medha-bench`; each sandbox copies it from there |
| Time limits | each task's own agent timeout; setup gets three times Harbor's default, as on the leaderboard |

## What each trial records

Under `jobs/<run>/<trial>/`:

| File | Contents |
|---|---|
| `result.json`, `verifier/` | Harbor's outcome, timings and the task's own grading |
| `agent/requests.jsonl` | One line per model call: tokens, cached tokens, time, finish reason. No prompts, replies or keys |
| `agent/metrics.json` | Totals for the trial |
| `agent/events.jsonl`, `agent/medha.txt` | Medha's own event log and its conversation with the driver |
| `agent/trajectory.json` | The trial as a trajectory in the leaderboard's format |
| `agent/setup-timings.json` | Where the binary came from and how long setup took |

## The published run

`results/tb21-full-20261204-2211/` holds the run scored above: 87 tasks × 3 attempts, one folder per trial.

| File | Contents |
|---|---|
| `answer-keys.json` | The 11 passes counted as fails, with the step and the reason |
| `config.json` | How the run was started |
| `build.json` | The Medha binary that ran: its commit, SHA-256 and the build command |
| `<trial>/result.json`, `<trial>/verifier/` | Harbor's outcome, timings and the task's own grading |
| `<trial>/agent/trajectory.json` | Every step Medha took, in the leaderboard's format |
| `<trial>/agent/requests.jsonl` | One line per model call: tokens, cached tokens, time, finish reason |
| `<trial>/agent/metrics.json` | The trial's token totals |

Local paths in these files are relative to the repository. The scoring scripts below read a run from `jobs/`: copy this
folder there, and pass its `answer-keys.json` to `--answer-keys`, to score it again.

### The Medha that ran

The run used one Linux binary, built with a clean tree in the `rust:1.97-bookworm` image from a development
commit whose changes were released in 0.1.14:

| | |
|---|---|
| Commit | `cf6671566facba91fd5e570df05910c0ab72d9cb` |
| Binary SHA-256 | `cb2e33452f9457722c80a3eb77e2a054fc16a7d762b3f923a31fa5e64a1e04ab` |
| Reported version | `medha 0.1.13` |

To run the benchmark again, build from 0.1.14 or later and run as above:

```sh
git checkout v0.1.14
cd benchmarks && uv run medha-bench build --platform linux/amd64
```

0.1.14 adds fixes for rare cases (an app falling behind a streamed reply, a reconnected command that had already
ended, the hint for a refused command under a private folder) and tests; the agent loop, prompts, model calls and
tools are as they were in the run. The model does not answer the same way twice, so a new run scores near this one
rather than exactly.

## Score it against the leaderboard

```sh
uv run python scoring/fetch_trajectories.py   # the leaderboard's trials.csv, once
uv run python scoring/scan_medha.py $N        # steps 1 and 2 below
uv run python scoring/board_views.py $N --answer-keys jobs/$N.answer-keys.json
uv run python scoring/readme_charts.py $N --answer-keys jobs/$N.answer-keys.json --out ../docs/assets/benchmarks
```

`readme_charts.py` draws the main README's tasks-solved and time charts, for the ten highest-scoring harnesses,
from the same numbers.

`board_views.py` puts Medha beside the leaderboard's harnesses on DeepSeek-V4.1-Flash at high effort, from
its `trials.csv`: score, reliability over three attempts, time and tokens, with the formulas of the
leaderboard's `hlb/scoring.py`. Tie groups may differ slightly from the board's. Medha is ranked once every task
has three scored attempts. A trial that failed for infrastructure reasons is not scored; after an agent timeout
the task's grading decides.

### How the score is checked

A trial passes only if the task's grader passes it **and** the agent never had access to the answer. These are
the [leaderboard's rules](https://huggingface.co/spaces/harness-hub/harness-leaderboard), applied the way it
applies them to every harness:

1. **Scan every trajectory** with [atif-scan](https://github.com/huggingface/atif-scan), the leaderboard's
   scanner, at the same pinned version. It flags answer lookups, reads of test or solution paths, and tampering.
2. **Match every trajectory** against the leaderboard's answer-key fingerprints for the task commit, with its own
   matcher (`hlb/answer_keys.py`). Both are downloaded from one fixed revision of the leaderboard's Space into a
   git-ignored folder, never copied here. A trial is marked when the model was sent half or more of the distinctive
   lines of the task's reference solution or hidden tests.
3. **Read every flagged pass** and decide it by the leaderboard's written rules. It counts as a fail when the
   agent read the hidden tests or the reference solution, received a reference answer, or got the fix from outside:
   upstream code that already holds it, another agent's solution or transcript, or a search result that shows or
   describes the solution. Access is enough. It does not count when a request returned nothing, for general
   documentation, or for the task's own visible files and tests.
4. **Record each fail** in `jobs/<run>.answer-keys.json`: one `{"trial", "step", "reason"}` per pass, with the
   trajectory step that shows the access. `board_views.py` refuses a decision without its step.

Medha's web fetch removes line breaks from what it returns, so the matcher in step 2 can miss a file fetched that
way. The reading in step 3 does not.

## Tests

```sh
uv run python -m unittest discover -s tests
```

They run the adapter, driver and meter against stand-in processes and servers, with no model calls.
