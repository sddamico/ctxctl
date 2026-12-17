# Phase 2 Tier 1 Replay Evaluation Report

Decision record for the Stage 1 (`ProxyFree`) vs. Stage 2 (`ResetProxy`) architecture gate, evaluated on historical multi-compaction coding sessions split by project lineage into `dev` (34 sessions) and frozen single-use `held-out` (33 sessions). The raw transcript corpus and extracted replay artifacts live outside git under `$XDG_STATE_HOME/ctxctl/eval-corpus/`.

## Methodology

- **Arms** (paired on every probe, isolated single-turn `claude -p --model opus --tools ""` with an MCP `EvalLock` ceiling strictly at `t_cut`, one event before each compaction boundary):
  1. `native-compact`: harness compaction summary only, no archive tools
  2. `native+lookup` (Stage 1): harness compaction summary + Stage 1 post-compaction `ArtifactTrail` injection + `context_inspect`/`context_search`/`context_read`
  3. `clear-no-lookup`: shared domain checkpoint (`build_checkpoint` with confirmed `ArtifactTrail` + verbatim human quotes), no archive tools
  4. `clear+lookup` (Stage 2): shared domain checkpoint + `context_inspect`/`context_search`/`context_read`
- **Probes** (deterministic, extracted strictly from events `<= t_cut`):
  - `artifact_trail`: exact confirmed edited/created file paths from the session's `ToolEffect` log
  - `exact_identifier`: earlier-window file paths and ticket keys dropped from the native compaction summary
  - `human_ask`: distinctive targets/constraints from the session's original explicit user request
- **Statistics**: paired session-cluster bootstrap (95% CI, resampled by session, not individual probe).
- **Predeclared gates** (committed in `crates/ctxctl-domain/src/checkpoint.rs` before opening `held-out`):
  - Stage 1 (`Go`): held-out recall `>= +10 pp` over `native-compact` AND exact identifier accuracy `>= 90%`
  - Stage 2 (`Go`): `clear+lookup` beats `native+lookup` by `>= +5 pp` at `k >= 3` with 95% CI lower bound `> 0`, Artifact Trail regression `<= 2 pp`, and modeled cost `<=` baseline

## Dev Split (`n = 24` probes / 8 sessions, `k = 4..22`)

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

| Arm | Overall | Trail | ExactID | HumanAsk | Total $ |
| --- | ---: | ---: | ---: | ---: | ---: |
| `native-compact` | 32.2% | 28.9% | 0.0% | 75.0% | $4.344 |
| `native+lookup` (Stage 1) | **92.6%** | **100.0%** | **93.3%** | 86.1% | $6.435 |
| `clear-no-lookup` | 56.9% | 100.0% | 6.7% | 87.5% | $5.807 |
| `clear+lookup` (Stage 2) | 87.5% | 100.0% | 80.0% | 87.5% | $6.533 |

- **Stage 1 (`native+lookup` vs. `native-compact`)**: `32.2% -> 92.6%` (**`+60.4 pp`**, 95% CI `[+51.9, +68.5]`, ExactID **`93.3%`**) -> **`Go`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, all `k`)**: `92.6% -> 87.5%` (`-5.1 pp`, 95% CI `[-13.4, +0.0]`) -> **`NoGo`**
- **Stage 2 (`clear+lookup` vs. `native+lookup`, `k >= 3`)**: `88.9% -> 87.0%` (`-1.9 pp`, 95% CI `[-5.6, +0.0]`, `n = 9`) -> **`NoGo`**
- **Cost**: `$6.533` vs. `$6.435` (Stage 2 slightly more expensive than Stage 1)

## Decision

**Ship Stage 1 (`ProxyFree`). Do not build Stage 2 (`ResetProxy` / `claude-ctx`).**

Giving frontier models a confirmed session `ArtifactTrail` after compaction plus exact literal and full-text archive lookup (`context_inspect`, `context_search`, `context_read`) captures `+60.4 pp` of held-out post-compaction recall (reaching `92.6%` overall and `100.0%` on the artifact trail). Replacing native compaction via a local HTTP proxy did not improve recall on either split and added cost and operational fragility.
