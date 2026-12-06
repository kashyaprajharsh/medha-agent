# Medha on Terminal-Bench 2.1 and DeepSWE v1.1

Medha's own backend, agent loop and tools on the two benchmarks of the [Harness Leaderboard](https://huggingface.co/spaces/harness-hub/harness-leaderboard),
[Terminal-Bench 2.1](https://github.com/harbor-framework/terminal-bench-2-1) and
[DeepSWE v1.1](https://github.com/datacurve-ai/deep-swe), run and scored the way the leaderboard runs and scores its
harnesses. These are our own runs, not entries on its site; everything needed to check them is here.

## Results

**DeepSeek-V4.1-Flash · reasoning effort high · 87 + 111 tasks · 3 attempts per task · runs of 4 and 6 December 2026**

Medha has the highest macro score of the 21 harnesses, **72.9%**, and the shortest time per trial, **10.4 minutes**.
Its 0.9-point lead over grok-build is within noise: by the leaderboard's paired bootstrap, it ties for first with 12
others. The other harnesses' numbers come from the leaderboard's published
[`trials.csv`](https://huggingface.co/buckets/harness-hub/harness-leaderboard/tree/results) (downloaded 5 December
2026); Medha's come from this folder's scripts on the runs' own logs.

### The leaderboard's main table

| Rank | Harness | Macro | 95% CI | Terminal-Bench 2.1 | DeepSWE v1.1 | Tokens / trial | Cost / trial | Cost / solve | Time / trial | Overall |
|---|---|---|---|---|---|---|---|---|---|---|
| =1 | **Medha** ¹ | **72.9%** | 66.8–79.0 | **78.5%** | 67.3% | 8.26M | $0.078 | $0.109 | **10.4 min** | 94.0 |
| =1 | grok-build ¹ | 72.0% | 65.8–78.1 | 78.2% | 65.8% | 9.25M | $0.075 | $0.105 | 16.3 min | 94.3 |
| =1 | openhands-sdk | 71.6% | 65.4–77.8 | 77.4% | 65.8% | 8.30M | $0.076 | $0.108 | 13.7 min | 93.5 |
| =1 | deepseek-harness | 71.5% | 65.3–77.7 | 73.9% | **69.1%** | 11.09M | $0.084 | $0.118 | 18.9 min | 91.2 |
| =1 | codex ¹ | 70.9% | 64.6–77.1 | 76.2% | 65.5% | 8.18M | **$0.063** | **$0.090** | 14.4 min | **98.0** |
| =1 | antigravity | 70.3% | 64.1–76.6 | 75.5% | 65.2% | 10.93M | $0.081 | $0.116 | 13.3 min | 90.9 |
| =1 | copilot-cli | 70.3% | 64.1–76.5 | 78.2% | 62.5% | 8.38M | $0.065 | $0.094 | 13.2 min | 96.6 |
| =1 | claude-code | 70.0% | 63.7–76.2 | 76.2% | 63.7% | 8.04M | $0.097 | $0.140 | 18.6 min | 86.7 |
| =1 | opencode | 69.8% | 63.5–76.1 | 74.7% | 64.9% | 9.87M | $0.072 | $0.104 | 14.4 min | 93.1 |
| =1 | mini-swe-agent | 68.9% | 62.6–75.3 | 72.4% | 65.5% | 11.88M | $0.093 | $0.136 | 23.0 min | 86.5 |
| =1 | cline | 68.8% | 62.5–75.1 | 76.6% | 61.0% | 9.20M | $0.073 | $0.108 | 14.5 min | 91.8 |
| =1 | zcode | 68.7% | 62.3–75.1 | 72.8% | 64.6% | 9.07M | $0.072 | $0.105 | 17.4 min | 92.3 |
| =1 | pi | 68.4% | 62.0–74.8 | 73.2% | 63.7% | 7.54M | $0.067 | $0.098 | 20.7 min | 94.0 |
| =14 | kimi-code | 69.0% | 62.7–75.2 | 78.2% | 59.8% | 9.10M | $0.074 | $0.109 | 13.3 min | 91.8 |
| =14 | fx | 67.2% | 60.9–73.6 | 74.7% | 59.8% | 9.60M | $0.081 | $0.122 | 16.8 min | 87.9 |
| =14 | qwen-code | 66.0% | 59.6–72.4 | 74.3% | 57.7% | 7.64M | $0.077 | $0.119 | 12.8 min | 87.9 |
| =14 | mistral-vibe | 65.7% | 59.2–72.2 | 71.6% | 59.8% | 8.54M | $0.071 | $0.109 | 14.7 min | 89.6 |
| =14 | openclaw | 65.2% | 58.6–71.8 | 67.0% | 63.4% | 7.89M | $0.064 | $0.098 | 13.7 min | 92.2 |
| =19 | reasonix | 64.1% | 57.7–70.5 | 74.7% | 53.5% | **7.20M** | $0.066 | $0.106 | 14.6 min | 90.0 |
| =19 | hermes | 63.9% | 57.3–70.5 | 66.3% | 61.6% | 8.76M | $0.073 | $0.114 | 15.1 min | 87.3 |
| =19 | oh-my-pi | 62.0% | 55.4–68.6 | 68.2% | 55.9% | 8.59M | $0.078 | $0.127 | 15.6 min | 83.9 |

Reading the table:

- **Macro** is the leaderboard's headline score: the mean of the two benchmarks' scores, each weighing the same. The
  95% CI is its own interval, as the leaderboard computes it.
- **Rank** `=1` means tied for first: tied with the group's first harness when the 95% interval of their paired
  difference covers zero (`hlb/scoring.py`, `paired_diff`).
- **¹** marks the Pareto frontier of macro score against cost per trial: no harness scores higher for less. Against
  time per trial, Medha alone is on it.
- **Tokens** are input plus output, averaged over every trial of both benchmarks.
- **Cost** is each trial's tokens at the leaderboard's price for the model, its cheapest admitted provider: $0.13 per
  million input tokens, $0.002 cached, $0.59 output ([`scoring/board.py`](scoring/board.py) reproduces its costs). An
  uncached input token costs 65 times a cached one, so the cache hit moves cost as much as the token count.
- **Overall** is the leaderboard's index: 70% score against the best, 30% cheapness against the cheapest.
- **Time** compares servers as well as harnesses: Medha's model ran on Sarvam's servers, the others' on the
  leaderboard's providers.
- **Bold** is the best in each column.

## Terminal-Bench 2.1

**Terminal-Bench 2.1 · DeepSeek-V4.1-Flash · reasoning effort high · 87 tasks × 3 attempts · run of 4 December 2026**

Medha scores **78.5%**, the highest of the 21 harnesses: 205 of 261 attempts passed, one more than each of the
next three, which score 78.2%. The difference is within noise: by the leaderboard's paired bootstrap, Medha ties for
first with 17 others. No trial failed for infrastructure reasons, so all 261 are scored.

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

## DeepSWE v1.1

**DeepSWE v1.1 · DeepSeek-V4.1-Flash · reasoning effort high · 111 tasks × 3 attempts · run of 6 December 2026**

Medha scores **67.3%**, second of the 21 harnesses at this setting after deepseek-harness (69.1%): 224 of 333
attempts passed. The difference is within noise: by the leaderboard's paired bootstrap, the two tie for first with
nine others. Each task asks for a feature in a real open-source project and is graded by hidden tests; these are the
leaderboard's 111 tasks at commit `0b9fabb`.

Two trials ended without a grade. One stopped because the model's server sent nothing for three minutes, three
times (tengo-destructuring-bindings); the leaderboard runs such an infrastructure failure again, and so did we: the
new attempt is scored, and it failed. The other's grading ran past the grader's 30-minute limit
(koota-query-predicates); the leaderboard counts that as a fail, and so does this score.

### Performance

| Rank | Harness | Score |
|---|---|---|
| =1 | deepseek-harness | 69.1% |
| =1 | **Medha** | **67.3%** |
| =1 | grok-build | 65.8% |
| =1 | openhands-sdk | 65.8% |
| =1 | codex | 65.5% |
| =1 | mini-swe-agent | 65.5% |
| =1 | antigravity | 65.2% |
| =1 | opencode | 64.9% |
| =1 | zcode | 64.6% |
| =1 | claude-code | 63.7% |
| =1 | pi | 63.7% |
| =12 | openclaw | 63.4% |
| =12 | copilot-cli | 62.5% |
| =12 | hermes | 61.6% |
| =12 | cline | 61.0% |
| =12 | fx | 59.8% |
| =12 | kimi-code | 59.8% |
| =12 | mistral-vibe | 59.8% |
| =19 | qwen-code | 57.7% |
| =19 | oh-my-pi | 55.9% |
| =19 | reasonix | 53.5% |

### Reliability

| Harness | All 3 | Average | At least 1 of 3 |
|---|---|---|---|
| deepseek-harness | **47.7%** | **69.1%** | 87.4% |
| **Medha** | 44.1% | 67.3% | **90.1%** |
| grok-build | 41.4% | 65.8% | 86.5% |
| openhands-sdk | **47.7%** | 65.8% | 84.7% |
| codex | 41.4% | 65.5% | 86.5% |
| mini-swe-agent | 46.8% | 65.5% | 82.0% |
| antigravity | 44.1% | 65.2% | 85.6% |
| opencode | 38.7% | 64.9% | 87.4% |
| zcode | 38.7% | 64.6% | 86.5% |
| claude-code | 37.8% | 63.7% | 85.6% |
| pi | 42.3% | 63.7% | 81.1% |
| openclaw | 35.1% | 63.4% | 87.4% |
| copilot-cli | 38.7% | 62.5% | 82.9% |
| hermes | 40.5% | 61.6% | 82.0% |
| cline | 34.2% | 61.0% | 81.1% |
| fx | 34.2% | 59.8% | 82.0% |
| kimi-code | 32.4% | 59.8% | 88.3% |
| mistral-vibe | 38.7% | 59.8% | 79.3% |
| qwen-code | 29.7% | 57.7% | 83.8% |
| oh-my-pi | 32.4% | 55.9% | 81.1% |
| reasonix | 27.0% | 53.5% | 76.6% |

Medha solves the most tasks at least once in three; deepseek-harness and openhands-sdk pass all three attempts more
often.

### Time and tokens

Per scored trial, averaged over all of a harness's trials, measured as for Terminal-Bench.

| Harness | Agent time | Model time | Tokens | Cache hit |
|---|---|---|---|---|
| **Medha** | **753 s** | **551 s** | 12,989,132 | 98.5% |
| qwen-code | 951 s | 746 s | 12,386,718 | 98.2% |
| openclaw | 991 s | 626 s | 12,189,177 | **99.4%** |
| kimi-code | 996 s | 795 s | 14,679,610 | 99.0% |
| antigravity | 1006 s | 754 s | 17,686,361 | 99.3% |
| copilot-cli | 1006 s | 773 s | 13,730,535 | **99.4%** |
| openhands-sdk | 1056 s | 690 s | 13,517,458 | 98.7% |
| reasonix | 1066 s | 802 s | **11,460,216** | 98.7% |
| mistral-vibe | 1084 s | 713 s | 13,657,051 | 99.2% |
| codex | 1131 s | 820 s | 13,550,845 | 99.3% |
| opencode | 1155 s | 856 s | 16,586,541 | 99.2% |
| hermes | 1163 s | 785 s | 14,325,241 | 98.9% |
| cline | 1180 s | 907 s | 15,080,284 | 99.0% |
| oh-my-pi | 1233 s | 1003 s | 13,778,580 | 98.9% |
| grok-build | 1253 s | 942 s | 15,089,183 | 99.1% |
| fx | 1276 s | 940 s | 15,470,404 | 99.0% |
| zcode | 1301 s | 880 s | 14,656,943 | 99.2% |
| claude-code | 1403 s | 1006 s | 13,052,296 | 95.8% |
| deepseek-harness | 1589 s | 1179 s | 18,599,605 | 99.1% |
| pi | 1756 s | 850 s | 12,803,806 | 98.8% |
| mini-swe-agent | 1816 s | 1341 s | 19,496,280 | 98.9% |

Medha's agent and model times are the shortest; as on Terminal-Bench, the time also compares Sarvam's servers with
the leaderboard's providers. Its tokens per trial are the fifth lowest of 21; a median trial made 85 model calls.

### The network and the answer key

DeepSWE's tasks ask for an agent phase without network, and this run kept to it: inside the sandbox only the model's
server was reachable. Medha tried to look something up in 134 of 335 trials, by web search, by fetching the
project's upstream code or from a package registry; every attempt was refused. The leaderboard's own DeepSWE runs of
this model gave the agent network access, and about half of their trials fetched or searched the upstream project;
those trials still count, except the 17 that reached the benchmark's own answers
([its incident note](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/cacd43eed86ee03cf6607db33362a3937e3b1719/docs/incidents/2026-10-22-deepswe-network.md)).

The checks of "How the score is checked" found no pass to count as a fail:

- **atif-scan** flagged 36 trials: 28 for the refused lookups, 8 for reading the repository's own git history, 2
  for reading git's hook setting, 1 for a probe of earlier agent sessions (a failed attempt). Every flagged pass was
  read: none reached an answer.
- **The answer-key matcher** found 9 trials, all three attempts of three tasks, that read lines of the reference
  solution. All came from the task's own repository, which the solution partly copies. The leaderboard leaves such
  lines out by scanning each task's image (its `scripts/image_answer_lines.py`); with the lines those three images
  ship left out, none of the 9 matches. No trial asked for a copy of the benchmark.
- **The leaderboard's lookup audit** found no lookup that reached the network.

### Where Medha fails

- **109 failed attempts, against 125 for an average harness on the same tasks** (each task's pass rate over the other
  20 harnesses).
- **Eleven tasks have no pass.** The other harnesses pass each of them at most 42% of the time (eicrud 25 of 60
  attempts, prometheus-transactional-reload-status 24, sqlfmt 17, gql and quill 12, kea 9, meriyah 8, happy-dom 7,
  bandit 4, pest and termenv 1).
- **Four tasks the others pass about nine times in ten passed two attempts of three:** abs-module-cache-flags,
  goreleaser-retry-publish-auditing, obsidian-linter-scoped-ignore-markers and opa-template-string-reconstruction.
  In Go tasks (goreleaser, opa, yaegi, onedump), a test Medha added declared a name the hidden tests declare too, so
  the package failed to compile and every hidden test with it.
- **Medha passed obsidian-linter-auto-table-of-contents once**, a task no other harness passes.

## What is here

| Path | Contents |
|---|---|
| `configs/sarvam-original-modal.toml` | The run profile: DeepSeek-V4.1-Flash on Sarvam, high effort, 3 attempts, 16 trials at once |
| `configs/suites.toml` | Task selections: `terminal-2-1-full-modal` and `deep-swe-full-modal` are the leaderboard's 87 and 111 tasks, at commits `d49e28f` and `0b9fabb` |
| `medha_bench/` | The runner: Medha's Harbor adapter, the model-call meter, the run driver inside each sandbox |
| `scoring/` | Scoring against the leaderboard: answer-key scan, per-task report, the leaderboard's views |
| `tests/` | Offline tests of the runner |
| `results/` | The published runs: every trial's trajectory, model-call log and grading, and the answer-key decisions |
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
SUITE=terminal-2-1-full-modal   # or deep-swe-full-modal
N=$SUITE-$(date +%Y%m%d-%H%M)
nohup perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \
  uv run medha-bench run --config configs/sarvam-original-modal.toml --suite $SUITE --name $N \
  > jobs/$N.console.log 2>&1 < /dev/null & disown
```

DeepSWE runs each sandbox on Modal's VM runtime, which has the IPv6 loopback some of its graders need. A trial that
fails for infrastructure reasons is run again with a suite of its own tasks (`deep-swe-rerun-modal`), as the
leaderboard reruns them.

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

## The published runs

| Folder | Run |
|---|---|
| `results/tb21-full-20261204-2211/` | Terminal-Bench 2.1: 87 tasks × 3 attempts |
| `results/dswe-full-20261206-1937/` | DeepSWE v1.1: 111 tasks × 3 attempts. Each file is gzipped (`gunzip -r` restores them) |
| `results/dswe-rerun-20261207-0110/` | The DeepSWE rerun: tengo-destructuring-bindings, which fills the slot of the trial the model server stalled, and koota-query-predicates, kept for the record but not scored |

Each holds one folder per trial:

| File | Contents |
|---|---|
| `answer-keys.json` | The passes counted as fails, with the step and the reason: 11 on Terminal-Bench, none on DeepSWE |
| `config.json` | How the run was started |
| `build.json` | The Medha binary that ran: its commit, SHA-256 and the build command |
| `<trial>/result.json`, `<trial>/verifier/` | Harbor's outcome, timings and the task's own grading |
| `<trial>/agent/trajectory.json` | Every step Medha took, in the leaderboard's format |
| `<trial>/agent/requests.jsonl` | One line per model call: tokens, cached tokens, time, finish reason |
| `<trial>/agent/metrics.json` | The trial's token totals |

Local paths in these files are relative to the repository. The scoring scripts below read a run from `jobs/`: copy this
folder there, and pass its `answer-keys.json` to `--answer-keys`, to score it again.

### The Medha that ran

Each run used one Linux binary, built with a clean tree in the `rust:1.97-bookworm` image:

| | Terminal-Bench 2.1 | DeepSWE v1.1 |
|---|---|---|
| Commit | `cf6671566facba91fd5e570df05910c0ab72d9cb` | `82dc9561931d0467682500cbc71adec892ed098e` |
| Binary SHA-256 | `cb2e33452f9457722c80a3eb77e2a054fc16a7d762b3f923a31fa5e64a1e04ab` | `b864450d6730b4084eeed55b2d5e41309a154690a764d37f9109232f847c6cb1` |
| Reported version | `medha 0.1.13` | `medha 0.1.14` |

The Terminal-Bench build is a development commit whose changes were released in 0.1.14. To run the benchmarks
again, build from 0.1.14 or later and run as above:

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
TB=tb21-full-20261204-2211 DS="dswe-full-20261206-1937 dswe-rerun-20261207-0110"
uv run python scoring/fetch_trajectories.py                          # the leaderboard's trials.csv, once
uv run python scoring/scan_medha.py $TB                              # steps 1 to 3 below
uv run python scoring/scan_medha.py $DS --benchmark deep-swe
uv run python scoring/board_views.py $TB --answer-keys jobs/$TB.answer-keys.json
uv run python scoring/board_views.py $DS --benchmark deep-swe --answer-keys jobs/dswe-full-20261206-1937.answer-keys.json
uv run python scoring/board_views.py --tb21 $TB --tb21-keys jobs/$TB.answer-keys.json \
  --deepswe $DS --deepswe-keys jobs/dswe-full-20261206-1937.answer-keys.json      # the main table
uv run python scoring/readme_charts.py --tb21 $TB --tb21-keys jobs/$TB.answer-keys.json \
  --deepswe $DS --deepswe-keys jobs/dswe-full-20261206-1937.answer-keys.json --out ../docs/assets/benchmarks
```

`board_views.py` puts Medha beside the leaderboard's harnesses on DeepSeek-V4.1-Flash at high effort, from
its `trials.csv`: score, reliability over three attempts, time and tokens, with the formulas of the
leaderboard's `hlb/scoring.py`; with `--tb21` and `--deepswe` it prints the main table, with the macro score, its
interval, cost, time, the Overall index and the Pareto frontiers. Tie groups follow the board's paired bootstrap.
Medha is ranked once every task has three scored attempts. A trial that failed for infrastructure reasons is not
scored; a later run's trial fills only a slot an earlier run lost that way. After an agent timeout the task's
grading decides, and a grading that runs past its own limit is a fail.

`readme_charts.py` draws the main README's charts from the same numbers: the macro score and time per trial
(`score.svg`, `time.svg`), and each benchmark's own (`tb21-*.svg`, `deepswe-*.svg`), for the ten highest-scoring
harnesses.

### How the score is checked

A trial passes only if the task's grader passes it **and** the agent never had access to the answer. These are
the [leaderboard's rules](https://huggingface.co/spaces/harness-hub/harness-leaderboard), applied the way it
applies them to every harness:

1. **Scan every trajectory** with [atif-scan](https://github.com/huggingface/atif-scan), the leaderboard's
   scanner, at the same pinned version. It flags answer lookups, reads of test or solution paths, and tampering.
2. **Match every trajectory** against the leaderboard's answer-key fingerprints for the task commit, with its own
   matcher (`hlb/answer_keys.py`). Its code is downloaded from one fixed revision of the leaderboard's Space into a
   git-ignored folder, never copied here. A trial is marked when the model was sent half or more of the distinctive
   lines of the task's reference solution or hidden tests, or asked for a copy of the benchmark. The leaderboard
   publishes Terminal-Bench's fingerprints; DeepSWE's are built with its own `build()` from the tasks, leaving out,
   as it does, the lines a task's image already ships (its `scripts/image_answer_lines.py`, run on the images of the
   tasks that match).
3. **Audit every lookup** with the leaderboard's lookup audit (`docs/deepswe-lookup-audit.py`): each call that
   fetches or searches the task's project or the benchmark, and what it got back.
4. **Read every flagged pass** and decide it by the leaderboard's written rules. It counts as a fail when the
   agent read the hidden tests or the reference solution, received a reference answer, or got the fix from outside:
   upstream code that already holds it, another agent's solution or transcript, or a search result that shows or
   describes the solution. Access is enough. It does not count when a request returned nothing, for general
   documentation, or for the task's own visible files and tests.
5. **Record each fail** in `jobs/<run>.answer-keys.json`: one `{"trial", "step", "reason"}` per pass, with the
   trajectory step that shows the access. `board_views.py` refuses a decision without its step.

Medha's web fetch removes line breaks from what it returns, so the matcher in step 2 can miss a file fetched that
way. The reading in step 4 does not.

## Tests

```sh
uv run python -m unittest discover -s tests
```

They run the adapter, driver and meter against stand-in processes and servers, with no model calls.
