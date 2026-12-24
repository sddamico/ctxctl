use serde::{Deserialize, Serialize};

use crate::bootstrap::BootstrapResult;

/// Predeclared numeric Stage 1 / Stage 2 decision gates committed before opening held-out data.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalGates {
    pub stage1_min_recall_gain_pp: f64,
    pub stage1_min_identifier_acc_pct: f64,
    pub stage2_min_k3_recall_gain_pp: f64,
    pub stage2_max_trail_regression_pp: f64,
    pub stage2_require_cost_le_baseline: bool,
}

impl Default for EvalGates {
    fn default() -> Self {
        Self {
            stage1_min_recall_gain_pp: 10.0,
            stage1_min_identifier_acc_pct: 90.0,
            stage2_min_k3_recall_gain_pp: 5.0,
            stage2_max_trail_regression_pp: 2.0,
            stage2_require_cost_le_baseline: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateDecision {
    Go,
    NoGo,
    Inconclusive(Vec<InconclusiveReason>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InconclusiveReason {
    NoPairs,
    NoPairsAtK3,
    NoIdentifierPairs,
    NoTrailPairs,
    UnknownCost,
    IntervalIncludesZero,
}

impl InconclusiveReason {
    pub fn as_str(self) -> &'static str {
        match self {
            InconclusiveReason::NoPairs => "no probe was scored in both arms",
            InconclusiveReason::NoPairsAtK3 => "no probe at k >= 3 was scored in both arms",
            InconclusiveReason::NoIdentifierPairs => "no exact identifier probe was scored in both arms",
            InconclusiveReason::NoTrailPairs => "no artifact trail probe was scored in both arms",
            InconclusiveReason::UnknownCost => "the cost of a probe is unknown",
            InconclusiveReason::IntervalIncludesZero => "the 95% interval of the gain includes zero",
        }
    }
}

/// A gate with a figure missing is `Inconclusive` whatever its other figures say. `None` is a figure
/// that no probe gave.
impl EvalGates {
    pub fn evaluate_stage1(&self, recall_gain_pp: Option<f64>, identifier_acc_pct: Option<f64>) -> GateDecision {
        let (Some(gain), Some(identifier_acc)) = (recall_gain_pp, identifier_acc_pct) else {
            return missing([
                (recall_gain_pp.is_none(), InconclusiveReason::NoPairs),
                (identifier_acc_pct.is_none(), InconclusiveReason::NoIdentifierPairs),
            ]);
        };
        if gain >= self.stage1_min_recall_gain_pp && identifier_acc >= self.stage1_min_identifier_acc_pct {
            GateDecision::Go
        } else {
            GateDecision::NoGo
        }
    }

    pub fn evaluate_stage2(
        &self,
        k3_recall: Option<BootstrapResult>,
        trail_diff_pp: Option<f64>,
        cost_ratio: Option<f64>,
    ) -> GateDecision {
        let trail_ok = trail_diff_pp.map(|diff| diff >= -self.stage2_max_trail_regression_pp);
        let cost_ok = if self.stage2_require_cost_le_baseline {
            cost_ratio.map(|ratio| ratio <= 1.0)
        } else {
            Some(true)
        };
        let (Some(k3), Some(trail_ok), Some(cost_ok)) = (k3_recall, trail_ok, cost_ok) else {
            return missing([
                (k3_recall.is_none(), InconclusiveReason::NoPairsAtK3),
                (trail_ok.is_none(), InconclusiveReason::NoTrailPairs),
                (cost_ok.is_none(), InconclusiveReason::UnknownCost),
            ]);
        };
        if k3.diff_pp >= self.stage2_min_k3_recall_gain_pp && trail_ok && cost_ok {
            if k3.ci95_low_pp > 0.0 {
                GateDecision::Go
            } else {
                GateDecision::Inconclusive(vec![InconclusiveReason::IntervalIncludesZero])
            }
        } else {
            GateDecision::NoGo
        }
    }
}

fn missing<const N: usize>(figures: [(bool, InconclusiveReason); N]) -> GateDecision {
    GateDecision::Inconclusive(
        figures
            .into_iter()
            .filter_map(|(is_missing, reason)| is_missing.then_some(reason))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gain(diff_pp: f64, ci95_low_pp: f64) -> Option<BootstrapResult> {
        Some(BootstrapResult {
            mean_baseline_pct: 50.0,
            mean_treatment_pct: 50.0 + diff_pp,
            diff_pp,
            ci95_low_pp,
            ci95_high_pp: diff_pp + 5.0,
            n_probes: 9,
            n_sessions: 3,
        })
    }

    #[test]
    fn eval_gates_distinguish_go_inconclusive_and_nogo() {
        use InconclusiveReason::*;
        let inconclusive = |reasons: &[InconclusiveReason]| GateDecision::Inconclusive(reasons.to_vec());
        let g = EvalGates::default();

        assert_eq!(g.evaluate_stage1(Some(12.0), Some(92.0)), GateDecision::Go);
        assert_eq!(g.evaluate_stage1(Some(8.0), Some(95.0)), GateDecision::NoGo);
        assert_eq!(g.evaluate_stage1(Some(12.0), None), inconclusive(&[NoIdentifierPairs]));
        assert_eq!(
            g.evaluate_stage1(None, None),
            inconclusive(&[NoPairs, NoIdentifierPairs])
        );

        assert_eq!(
            g.evaluate_stage2(gain(6.5, 1.2), Some(-0.5), Some(0.98)),
            GateDecision::Go
        );
        assert_eq!(
            g.evaluate_stage2(gain(6.5, -0.4), Some(0.0), Some(0.98)),
            inconclusive(&[IntervalIncludesZero])
        );
        assert_eq!(
            g.evaluate_stage2(gain(6.5, 1.2), Some(-3.5), Some(0.98)),
            GateDecision::NoGo
        );
        assert_eq!(
            g.evaluate_stage2(gain(6.5, 1.2), Some(0.0), Some(1.15)),
            GateDecision::NoGo
        );

        assert_eq!(
            g.evaluate_stage2(gain(6.5, 1.2), None, Some(0.98)),
            inconclusive(&[NoTrailPairs])
        );
        assert_eq!(
            g.evaluate_stage2(gain(6.5, 1.2), Some(0.0), None),
            inconclusive(&[UnknownCost])
        );
        // A run with missing data settles nothing, not even that a gate failed.
        assert_eq!(
            g.evaluate_stage2(gain(-6.5, -9.0), Some(0.0), None),
            inconclusive(&[UnknownCost])
        );
        assert_eq!(
            g.evaluate_stage2(None, Some(0.0), Some(0.98)),
            inconclusive(&[NoPairsAtK3])
        );
    }
}
