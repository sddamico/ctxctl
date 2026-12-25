//! Puts the windows of several sessions together, and says how far their probes stand on their own.

use std::collections::BTreeSet;

use crate::probes::{EvalProbe, ReplayWindow, SessionWindows};

/// Sessions that share more of their events than this are reported. Any two share a few, such as the
/// result of a command that prints nothing.
const RELATED_ABOVE_PCT: f64 = 20.0;

/// Windows in which no question is asked twice.
#[derive(Debug, Default)]
pub struct ProbeSet {
    pub windows: Vec<ReplayWindow>,
    pub left_out: LeftOut,
    asked: BTreeSet<Question>,
    /// Of each session with a window.
    events: Vec<(String, BTreeSet<u64>)>,
}

/// What an extraction didn't use of the sessions that it read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// Compactions without a summary that can be read.
    pub without_summary: usize,
    /// Probes that ask what another one in the set does, and expect the same answer.
    pub repeated_probes: usize,
}

/// Two sessions that hold many of the same events, as when one is a fork of the other. Their scores aren't
/// independent, so an interval that resamples sessions comes out too narrow.
#[derive(Clone, Debug, PartialEq)]
pub struct RelatedSessions {
    pub sessions: [String; 2],
    /// The part of the shorter session's events that the other one has too.
    pub shared_pct: f64,
}

/// The question and the answer it expects. Every session's trail probe is worded the same.
type Question = (String, Vec<String>);

impl ProbeSet {
    /// Adds up to `max_windows` of a session's windows, the latest first, and leaves out the probes that the
    /// set has already.
    pub fn add(&mut self, session: SessionWindows, max_windows: usize) {
        self.left_out.without_summary = self.left_out.without_summary.saturating_add(session.without_summary);
        let mut added = 0_usize;
        for mut window in session.windows.into_iter().rev() {
            if added == max_windows {
                break;
            }
            let probes = window.probes.len();
            window.probes.retain(|probe| self.asked.insert(question(probe)));
            let repeated = probes.saturating_sub(window.probes.len());
            self.left_out.repeated_probes = self.left_out.repeated_probes.saturating_add(repeated);
            if !window.probes.is_empty() {
                added = added.saturating_add(1);
                self.windows.push(window);
            }
        }
        if added > 0 {
            self.events.push((session.session_id, session.events));
        }
    }

    pub fn related_sessions(&self) -> Vec<RelatedSessions> {
        let pairs = (1..).zip(&self.events).flat_map(|(next, one)| {
            let others = self.events.iter().skip(next);
            others.map(move |other| (one, other))
        });
        pairs
            .filter_map(|((one, its_events), (other, their_events))| {
                let shorter = its_events.len().min(their_events.len()).max(1);
                let shared_pct = its_events.intersection(their_events).count() as f64 / shorter as f64 * 100.0;
                (shared_pct > RELATED_ABOVE_PCT).then(|| RelatedSessions {
                    sessions: [one.clone(), other.clone()],
                    shared_pct,
                })
            })
            .collect()
    }
}

fn question(probe: &EvalProbe) -> Question {
    (probe.question.clone(), probe.expected_tokens.clone())
}
