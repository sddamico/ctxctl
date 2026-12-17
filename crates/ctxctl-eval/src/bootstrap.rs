use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairedObservation {
    pub session_id: String,
    pub probe_id: String,
    pub baseline_score: f64,
    pub treatment_score: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BootstrapResult {
    pub mean_baseline_pct: f64,
    pub mean_treatment_pct: f64,
    pub diff_pp: f64,
    pub ci95_low_pp: f64,
    pub ci95_high_pp: f64,
    pub n_probes: usize,
    pub n_sessions: usize,
}

/// Deterministic session-cluster paired bootstrap (resamples whole session clusters to avoid
/// underestimating variance when multiple probes share a session).
pub fn session_cluster_bootstrap(observations: &[PairedObservation], iterations: usize, seed: u64) -> BootstrapResult {
    if observations.is_empty() {
        return BootstrapResult {
            mean_baseline_pct: 0.0,
            mean_treatment_pct: 0.0,
            diff_pp: 0.0,
            ci95_low_pp: 0.0,
            ci95_high_pp: 0.0,
            n_probes: 0,
            n_sessions: 0,
        };
    }

    let mut clusters: BTreeMap<&str, Vec<&PairedObservation>> = BTreeMap::new();
    for obs in observations {
        clusters.entry(obs.session_id.as_str()).or_default().push(obs);
    }
    let cluster_list: Vec<Vec<&PairedObservation>> = clusters.into_values().collect();
    let n_sessions = cluster_list.len();
    let n_probes = observations.len();

    let mean_base = observations.iter().map(|o| o.baseline_score).sum::<f64>() / n_probes as f64;
    let mean_treat = observations.iter().map(|o| o.treatment_score).sum::<f64>() / n_probes as f64;
    let diff_pp = (mean_treat - mean_base) * 100.0;

    let mut rng = XorShift64(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed });
    let iters = iterations.max(100);
    let mut diffs = Vec::with_capacity(iters);

    for _ in 0..iters {
        let mut sum_diff = 0.0;
        let mut count = 0usize;
        for _ in 0..n_sessions {
            let idx = (rng.next_u64() as usize) % n_sessions;
            for obs in &cluster_list[idx] {
                sum_diff += obs.treatment_score - obs.baseline_score;
                count += 1;
            }
        }
        diffs.push((sum_diff / count.max(1) as f64) * 100.0);
    }
    diffs.sort_by(|a, b| a.total_cmp(b));

    let low_idx = ((iters as f64) * 0.025).floor() as usize;
    let high_idx = (((iters as f64) * 0.975).ceil() as usize).min(iters - 1);

    BootstrapResult {
        mean_baseline_pct: mean_base * 100.0,
        mean_treatment_pct: mean_treat * 100.0,
        diff_pp,
        ci95_low_pp: diffs[low_idx],
        ci95_high_pp: diffs[high_idx],
        n_probes,
        n_sessions,
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_produces_positive_ci_for_consistent_gain() {
        let obs: Vec<PairedObservation> = (0..10)
            .map(|i| PairedObservation {
                session_id: format!("s{i}"),
                probe_id: format!("p{i}"),
                baseline_score: 0.4,
                treatment_score: 0.8,
            })
            .collect();
        let res = session_cluster_bootstrap(&obs, 1_000, 42);
        assert!((res.diff_pp - 40.0).abs() < 1e-6);
        assert!(res.ci95_low_pp > 30.0);
    }
}
