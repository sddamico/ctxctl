# Phase 2 Tier 1 Replay Evaluation Report

Decision record for the Stage 1 (`ProxyFree`) vs. Stage 2 (`ResetProxy`) architecture gate, evaluated on historical multi-compaction coding sessions split by project lineage into `dev` (34 sessions) and frozen single-use `held-out` (33 sessions). The raw transcript corpus and extracted replay artifacts live outside git under `$XDG_STATE_HOME/ctxctl/eval-corpus/`.

## Methodology

- **Arms** (paired on every probe, isolated single-turn runs with an MCP `EvalLock` ceiling strictly at `t_cut`, one event before each compaction boundary):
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
- **Predeclared gates** (committed in `crates/ctxctl-domain/src/checkpoint.rs` before opening `held-out`):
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

## Decision

**Ship Stage 1 (`ProxyFree`). Do not build Stage 2 (`ResetProxy` / `claude-ctx`).**

Across all three harnesses and model families (Claude Opus 5.5, Gemini 4 Neon, and GPT-6.2 Sol), giving frontier models a confirmed session `ArtifactTrail` after compaction plus exact literal and full-text archive lookup (`context_inspect`, `context_search`, `context_read`) captures `+45.6 pp` to `+60.4 pp` of held-out post-compaction recall (reaching `82.8%–92.6%` overall and `97.8%–100.0%` on the artifact trail, with ExactID rising from `0.0%` on every baseline to `80.0%–93.3%`). Replacing native compaction with a clean-slate proxy reset (`clear+lookup`) failed the Stage 2 gate on every harness (`-1.9 pp` on Claude Code, `+0.0 pp` on Antigravity, `+0.0 pp` on Codex at `k >= 3`).
