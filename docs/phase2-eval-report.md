# Phase 2 Tier 1 Replay Evaluation Report

Decision record for the Stage 1 (`ProxyFree`) vs. Stage 2 (`ResetProxy`) architecture gate, evaluated on historical multi-compaction coding sessions split by project lineage into `dev` (34 sessions) and frozen single-use `held-out` (33 sessions). The raw transcript corpus and extracted replay artifacts live outside git under `$XDG_STATE_HOME/ctxctl/eval-corpus/`. `ctxctl-eval`, which ran these evals, is Rust code that this repository had up to tag `v0.1.19`, along with a glossary of its terms.

## Methodology

- **Arms** (paired on every probe, isolated single-turn runs with an MCP server that reads nothing after `t_cut`, one event before each compaction boundary):
  1. `native-compact`: harness compaction summary only, no archive tools
  2. `native+lookup` (Stage 1): harness compaction summary + Stage 1 post-compaction `ArtifactTrail` injection + `context_inspect`/`context_search`/`context_read`
  3. `clear-no-lookup`: shared domain checkpoint (`build_checkpoint` with confirmed `ArtifactTrail` + verbatim human quotes), no archive tools
  4. `clear+lookup` (Stage 2): shared domain checkpoint + `context_inspect`/`context_search`/`context_read`
- **Per-harness isolation** (all three harnesses evaluated on the exact same frozen 36-probe held-out set, standard-tier models):
  - **Claude Code (`opus`)**: `claude -p --model opus --tools "" --strict-mcp-config --no-session-persistence`, with a cutoff-locked `ctxctl mcp` server only on lookup arms. Cost reported directly by `claude --output-format json`.
  - **Codex (`gpt-6.2-sol`, reasoning effort `medium`)**: `codex exec --ignore-user-config --ephemeral --sandbox read-only --json -C <empty_tmp_dir>` with `features.shell_tool=false`, `features.unified_exec=false`, `features.plugins=false`, `features.apps=false`, and cutoff-locked `mcp_servers.ctxctl` only on lookup arms. Cost modeled from `turn.completed` token usage via `ModelCatalog`.
  - **Antigravity (`agy`, `gemini-4-neon-medium`)**: `agy --model gemini-4-neon-medium --output-format json --disable-slash-commands` in an empty temp workspace with a local `PreToolUse` sandbox hook that denies all tools on baseline arms and permits only the cutoff-locked `ctxctl-eval_archive` MCP server on lookup arms (`CTXCTL_AGY_METER=0`). Cost modeled from `usage` token counts via `ModelCatalog`.
- **Probes** (deterministic, extracted strictly from events `<= t_cut`):
  - `artifact_trail`: exact confirmed edited/created file paths from the session's `ToolEffect` log
  - `exact_identifier`: earlier-window file paths and ticket keys dropped from the native compaction summary
  - `human_ask`: distinctive targets/constraints from the session's original explicit user request
- **Statistics**: paired session-cluster bootstrap (95% CI, resampled by session, not individual probe).
- **Predeclared gates** (committed before opening `held-out`, now in `crates/ctxctl-eval/src/gates.rs` at tag `v0.1.19`):
  - Stage 1 (`Go`): held-out recall `>= +10 pp` over `native-compact` AND exact identifier accuracy `>= 90%`
  - Stage 2 (`Go`): `clear+lookup` beats `native+lookup` by `>= +5 pp` at `k >= 3` with 95% CI lower bound `> 0`, Artifact Trail regression `<= 2 pp`, and modeled cost `<=` baseline

## Dev Split — Claude Code (`opus`, `n = 24` probes / 8 sessions, `k = 4..22`)

| Arm | Overall | Trail | ExactID | HumanAsk | Total $ |
| --- | ---: | ---: | ---: | ---: | ---: |
| `native-compact` | 24.6% | 5.0% | 0.0% | 68.8% | $3.353 |
| `native+lookup` (Stage 1) | 81.7% | 45.0% | 100.0% | 100.0% | $5.061 |
| `clear-no-lookup` | 45.4% | 42.5% | 0.0% | 93.8% | $4.763 |
| `clear+lookup` (Stage 2) | 79.2% | 37.5% | 100.0% | 100.0% | $5.596 |

- Stage 1 vs. native: `+57.1 pp` (95% CI `[+42.4, +71.1]`), ExactID `100.0%` -> **`Go`**
- Stage 2 vs. Stage 1 (`k >= 3`): `-2.5 pp` (95% CI `[-5.8, +0.0]`) -> **`NoGo`**

Inspecting `dev` surfaced two real bugs in `ctxctl` (empty Claude `tool_result` bodies dropping `Edit`/`Write` confirmations and unbounded reads/execs in `context_inspect(detail="trail")`) and two eval prompt/extractor issues (slash-command XML wrapper tags in `human_ask` and root-prefix grouping in `trail` answers). All four were fixed before extracting `held-out`.

## Frozen Held-Out Split (`n = 36` probes / 12 Claude + Codex sessions, `k = 1..8`)

### Cross-Harness Summary

| Harness (Model) | Native Only | Native + `ctxctl` (Stage 1) | Stage 1 Lift (95% CI) | Trail | ExactID | HumanAsk | Proxy Reset (`clear+lookup`) | Stage 2 @ `k >= 3` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code (`opus`) | 32.2% | **92.6%** | **+60.4 pp** `[+51.9, +68.5]` | 100.0% | 93.3% | 86.1% | 87.5% (`-5.1 pp`) | `-1.9 pp` (`NoGo`) |
| Antigravity (`gemini-4-neon-medium`) | 32.2% | **89.7%** | **+57.5 pp** `[+48.7, +65.7]` | 97.8% | 93.3% | 79.2% | 90.3% (`+0.6 pp`) | `+0.0 pp` (`NoGo`) |
| Codex (`gpt-6.2-sol`) | 37.2% | **82.8%** | **+45.6 pp** `[+37.2, +53.9]` | 97.8% | 80.0% | 75.0% | 82.8% (`+0.0 pp`) | `+0.0 pp` (`NoGo`) |

### Claude Code (`opus`)

| Arm | Overall | Trail | ExactID | HumanAsk | Total $ |
| --- | ---: | ---: | ---: | ---: | ---: |
| `native-compact` | 32.2% | 28.9% | 0.0% | 75.0% | $4.344 |
| `native+lookup` (Stage 1) | **92.6%** | **100.0%** | **93.3%** | 86.1% | $6.435 |
| `clear-no-lookup` | 56.9% | 100.0% | 6.7% | 87.5% | $5.807 |
| `clear+lookup` (Stage 2) | 87.5% | 100.0% | 80.0% | 87.5% | $6.533 |

- **Stage 1 (`native+lookup` vs. `native-compact`)**: `32.2% -> 92.6%` (**`+60.4 pp`**, 95% CI `[+51.9, +68.5]`, ExactID **`93.3%`**) -> **`Go`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, all `k`)**: `92.6% -> 87.5%` (`-5.1 pp`, 95% CI `[-13.4, +0.0]`) -> **`NoGo`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, `k >= 3`)**: `88.9% -> 87.0%` (`-1.9 pp`, 95% CI `[-5.6, +0.0]`, `n = 9`) -> **`NoGo`**

### Antigravity (`agy`, `gemini-4-neon-medium`)

| Arm | Overall | Trail | ExactID | HumanAsk | Total $ |
| --- | ---: | ---: | ---: | ---: | ---: |
| `native-compact` | 32.2% | 28.9% | 0.0% | 75.0% | $2.389 |
| `native+lookup` (Stage 1) | **89.7%** | **97.8%** | **93.3%** | 79.2% | $8.346 |
| `clear-no-lookup` | 55.6% | 100.0% | 6.7% | 83.3% | $3.022 |
| `clear+lookup` (Stage 2) | 90.3% | 100.0% | 93.3% | 79.2% | $6.919 |

- **Stage 1 (`native+lookup` vs. `native-compact`)**: `32.2% -> 89.7%` (**`+57.5 pp`**, 95% CI `[+48.7, +65.7]`, ExactID **`93.3%`**) -> **`Go`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, all `k`)**: `89.7% -> 90.3%` (`+0.6 pp`, 95% CI `[-7.8, +8.3]`) -> **`NoGo`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, `k >= 3`)**: `88.9% -> 88.9%` (`+0.0 pp`, 95% CI `[+0.0, +0.0]`, `n = 9`) -> **`NoGo`**

### Codex (`gpt-6.2-sol`)

| Arm | Overall | Trail | ExactID | HumanAsk | Total $ |
| --- | ---: | ---: | ---: | ---: | ---: |
| `native-compact` | 37.2% | 48.9% | 0.0% | 75.0% | $0.839 |
| `native+lookup` (Stage 1) | **82.8%** | **97.8%** | **80.0%** | 75.0% | $2.357 |
| `clear-no-lookup` | 52.2% | 97.8% | 6.7% | 75.0% | $1.021 |
| `clear+lookup` (Stage 2) | 82.8% | 97.8% | 80.0% | 75.0% | $2.067 |

- **Stage 1 (`native+lookup` vs. `native-compact`)**: `37.2% -> 82.8%` (**`+45.6 pp`**, 95% CI `[+37.2, +53.9]`, ExactID **`80.0%`**) — exceeds the `+10 pp` recall lift threshold by `+35.6 pp`; the three ExactID misses (out of 15) all occurred on the 3 Codex-origin transcripts (it scored `100.0%` ExactID across the 9 Claude-origin transcripts), keeping ExactID below the strict `>= 90%` single-harness gate.
- **Stage 2 (`clear+lookup` vs. `native+lookup`, all `k`)**: `82.8% -> 82.8%` (`+0.0 pp`, 95% CI `[+0.0, +0.0]`) -> **`NoGo`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, `k >= 3`)**: `77.8% -> 77.8%` (`+0.0 pp`, 95% CI `[+0.0, +0.0]`, `n = 9`) -> **`NoGo`**

### Corrections (December 22, 2026)

- **The ExactID misses on Codex-origin transcripts were bad questions.** Two of the three clues were `(await tools.exec_command({cmd:"cat`, which fits dozens of commands, and the third expected `CLAUDE.md/AGENTS.md`, which is two file names rather than a path. Claude Code and Antigravity missed some of the same probes. The generator now skips a clue that fits more than one answer. The scores above stand as measured; a new claim needs a new held-out set
- **The trail scores cover Claude-origin transcripts only.** Through v0.1.7, `ctxctl` recorded no file edits from Codex transcripts, so those three sessions produced no trail probes and the gap went unnoticed

## Decision

**Ship Stage 1 (`ProxyFree`). Do not build Stage 2 (`ResetProxy` / `claude-ctx`).**

Across all three harnesses and model families (Claude Opus 5.5, Gemini 4 Neon, and GPT-6.2 Sol), giving frontier models a confirmed session `ArtifactTrail` after compaction plus exact literal and full-text archive lookup (`context_inspect`, `context_search`, `context_read`) captures `+45.6 pp` to `+60.4 pp` of held-out post-compaction recall (reaching `82.8%-92.6%` overall and `97.8%-100.0%` on the artifact trail, with ExactID rising from `0.0%` on every baseline to `80.0%-93.3%`). Replacing native compaction with a clean-slate proxy reset (`clear+lookup`) failed the Stage 2 gate on every harness (`-1.9 pp` on Claude Code, `+0.0 pp` on Antigravity, `+0.0 pp` on Codex at `k >= 3`).

## Limits of this evidence

The published records are complete: every probe ran in every arm, with an answer and a cost. These are the weaknesses in what was asked. None of them favors Stage 2.

- **The questions repeat**: the 36 probes are 25 distinct questions. All nine ExactID probes from Claude Code sessions are the same one
- **The sessions are related**: the 12 sessions come from two projects, and three pairs of them share over 20% of their rows. With the repeats, this makes the published intervals too narrow
- **The three `human_ask` probes from Codex sessions are flawed**: one takes its expected answer from injected AGENTS.md text, and the other two take a later reply for the original request
- **`native-compact` had nothing to answer from in the three Codex sessions**: their native summaries are empty, which covers 9 of the 36 probes. On the probes from Claude Code sessions alone, Stage 1's lift is still `+50 pp` to `+57 pp`
- **`k >= 3` had little room to show a gain**: one of its nine probes is the one with the AGENTS.md answer. On the other eight, Stage 1 scores 87.5% to 100%, and Stage 2 differs from it by `-12.5 pp` on Claude Code and `+0.0 pp` on Codex and Antigravity
- **The dev split is the better support for the Stage 2 decision**: its 24 probes at `k = 4..22` left room to improve, and Stage 2 still came out at `-2.5 pp`. But it is the set that the tools were tuned on, and it comes from one project

The evals don't show whether a reset helps on harder questions or over several turns, or what Codex's real compaction summary would have scored.

`ctxctl-eval replay extract` now leaves out a compaction without a readable summary, asks each question once in a set, and names the sessions that share events.

## Live Coding Benchmarks (Harbor, Codex `gpt-6.2-sol`)

To check end-to-end coding behavior beyond single-turn replay probes, we ran paired A/B trials in [Harbor](https://github.com/laude-institute/harbor) (`0.29.0`, Podman sandboxes) comparing stock `codex` against `ctxctl-codex` (the same Codex adapter plus the static `v0.1.3` `ctxctl` binary, `plugin/codex/hooks.json`, `[mcp_servers.ctxctl]`, and `plugin/skills/ctxctl/SKILL.md`). Both arms used `openai/gpt-6.2-sol` and identical verifier suites.

### 1. Default Context Window (`475k`) — Zero-Overhead Check

We ran `ibragim-badertdinov/hard12` (12 verified tasks from Terminal-Bench 4.0, DeepSWE 1.1, SWE-rebench, LongTail-SWE, and SWE-bench Pro V2) plus `stripe-clone` and `zstd-decoder` from `abundant/swe-marathon` (and a `rust-c-compiler` baseline). Two `hard12` tasks (`agentjido__req_llm-908` and `marimo-team__marimo-9754-noleak`) failed identically during Harbor's container `npm install` setup before the agent started and are excluded from both arms.

| Suite | Arm | Score | Compactions | Peak Ctx | Input Tokens (Cache %) | Output Tokens | Wall Time | `ctxctl` MCP Calls |
| --- | --- | --- | ---: | --- | ---: | ---: | ---: | ---: |
| `hard12` (10 tasks) | `codex` (baseline) | 9 / 10 full pass | 0 | 29k-78k | 9.19M (95.8%) | 101.6k | 54.2m | 0 |
| `hard12` (10 tasks) | `ctxctl-codex` | 9 / 10 full pass | 0 | 28k-69k | 8.52M (95.6%) | 88.1k | 50.6m | 0 |
| `stripe-clone` | `codex` (baseline) | 77 / 83 tests (11/12 gates) | 0 | 31.7k | 306k (92.9%) | 11.2k | 6.8m | 0 |
| `stripe-clone` | `ctxctl-codex` | 82 / 83 tests (11/12 gates) | 0 | 30.4k | 360k (94.3%) | 11.1k | 6.5m | 0 |
| `zstd-decoder` | `codex` (baseline) | 43 / 43 tests (1.0) | 0 | 41.9k | 310k (89.8%) | 9.8k | 8.8m | 0 |
| `zstd-decoder` | `ctxctl-codex` | 43 / 43 tests (1.0) | 0 | 42.9k | 321k (89.8%) | 10.6k | 4.3m | 0 |

Even `rust-c-compiler` (25.2m baseline, 873/894 tests, 5.11M input tokens) peaked at `123k` tokens — 26% of `gpt-6.2-sol`'s `475k` window — with 0 compactions. Single-prompt coding benchmarks rarely accumulate enough turn history to trigger compaction at `475k`; across all 12 completed paired tasks, having `ctxctl` installed caused zero regressions and zero measurable overhead.

### 2. Forced-Compaction Coding A/B (`model_auto_compact_token_limit = 30000`)

To exercise post-compaction behavior inside real coding loops, we ran 4 multi-file tasks (`sqlfmt-create-table-ddl-formatting`, `helm-array-merge-strategies`, `stripe-clone`, and `zstd-decoder`) with `model_auto_compact_token_limit = 30000` on both arms:

| Task | Arm | Score | Compactions | Hook Injects | MCP Calls | Input Tokens | Output Tokens | Wall Time |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `sqlfmt` | `baseline` | 1.0 (32/32 F2P) | 9 | 0 | 0 | 1.08M | 11.4k | 10.2m |
| `sqlfmt` | `ctxctl` | 1.0 (32/32 F2P) | 7 | 7 | 0 | 954k | 9.6k | 9.0m |
| `helm` | `baseline` | 1.0 (47/47 F2P) | 4 | 0 | 0 | 922k | 11.1k | 9.4m |
| `helm` | `ctxctl` | 1.0 (47/47 F2P) | 4 | 4 | 0 | 896k | 10.2k | 8.9m |
| `stripe-clone` | `baseline` | 0.0 (77/83 tests) | 1 | 0 | 0 | 392k | 13.7k | 7.9m |
| `stripe-clone` | `ctxctl` | **1.0 (83/83 tests)** | 1 | 1 | 0 | 390k | 12.4k | 7.4m |
| `zstd-decoder` | `baseline` | 1.0 (43/43 tests) | 4 | 0 | 0 | 620k | 12.3k | 7.7m |
| `zstd-decoder` | `ctxctl` | 1.0 (43/43 tests) | 4 | 4 | 0 | 538k | 11.2k | 6.6m |
| **Total** | **`baseline`** | **3 / 4** | **18** | **0** | **0** | **3.02M** (88.1% cache) | **48.5k** | **35.2m** |
| **Total** | **`ctxctl`** | **4 / 4** | **16** | **16** | **0** | **2.78M** (87.7% cache) | **43.3k** | **31.9m** |

Key observations:
- **Consistent efficiency lift**: on all 4 tasks, `ctxctl` used fewer input tokens (`-7.9%` total), fewer output tokens (`-10.6%` total), and less wall time (`-9.4%` total), while passing `4/4` vs. `3/4` on baseline (`stripe-clone` rose from `77/83` to `83/83`).
- **The hook fired on all 16 compactions**, and the agent made 0 MCP archive calls. The injected trail listed recent commands but no edited files, because v0.1.3 didn't record Codex's edits (see Corrections). These runs therefore don't show what a full trail does, and the lift can't be credited to one.
- **Sample-size caveat**: `N = 4` is too small for pass-rate significance on its own; treat the pass-rate flip as directional alongside the 4-for-4 token and wall-time reduction.
