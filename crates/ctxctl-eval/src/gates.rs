use serde::{Deserialize, Serialize};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateDecision {
    Go,
    NoGo,
    Inconclusive,
}

impl EvalGates {
    pub fn evaluate_stage1(&self, recall_gain_pp: f64, identifier_acc_pct: f64) -> GateDecision {
        if recall_gain_pp >= self.stage1_min_recall_gain_pp && identifier_acc_pct >= self.stage1_min_identifier_acc_pct
        {
            GateDecision::Go
        } else {
            GateDecision::NoGo
        }
    }

    pub fn evaluate_stage2(
        &self,
        k3_recall_gain_pp: f64,
        k3_ci_low_pp: f64,
        trail_diff_pp: f64,
        cost_ratio: f64,
    ) -> GateDecision {
        let cost_ok = !self.stage2_require_cost_le_baseline || cost_ratio <= 1.0;
        let trail_ok = trail_diff_pp >= -self.stage2_max_trail_regression_pp;
        if k3_recall_gain_pp >= self.stage2_min_k3_recall_gain_pp && k3_ci_low_pp > 0.0 && trail_ok && cost_ok {
            GateDecision::Go
        } else if k3_recall_gain_pp >= self.stage2_min_k3_recall_gain_pp && k3_ci_low_pp <= 0.0 && trail_ok && cost_ok {
            GateDecision::Inconclusive
        } else {
            GateDecision::NoGo
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_gates_distinguish_go_inconclusive_and_nogo() {
        let g = EvalGates::default();
        assert_eq!(g.evaluate_stage1(12.0, 92.0), GateDecision::Go);
        assert_eq!(g.evaluate_stage1(8.0, 95.0), GateDecision::NoGo);
        assert_eq!(g.evaluate_stage2(6.5, 1.2, -0.5, 0.98), GateDecision::Go);
        assert_eq!(g.evaluate_stage2(6.5, -0.4, 0.0, 0.98), GateDecision::Inconclusive);
        assert_eq!(g.evaluate_stage2(6.5, 1.2, -3.5, 0.98), GateDecision::NoGo);
        assert_eq!(g.evaluate_stage2(6.5, 1.2, 0.0, 1.15), GateDecision::NoGo);
    }
}
