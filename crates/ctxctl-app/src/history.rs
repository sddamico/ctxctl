//! All that a session holds, for an eval that replays it.

use ctxctl_domain::{ArchivedEvent, ArtifactTrail, CompactionGeneration, HumanQuote};

use crate::{AppError, BoundSession, CtxApp};

/// A session as it was at its binding's cutoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHistory {
    /// In the order they happened.
    pub events: Vec<ArchivedEvent>,
    pub human_quotes: Vec<HumanQuote>,
    pub trail: ArtifactTrail,
    pub compactions: CompactionGeneration,
}

impl CtxApp {
    /// Fails if any event can't be read back, because an eval would then measure an incomplete history.
    pub fn history(&self, session: BoundSession) -> Result<SessionHistory, AppError> {
        let archive = self.up_to_date_archive(&session)?;
        Ok(SessionHistory {
            events: archive.load_redacted_events()?,
            human_quotes: archive.load_human_quotes()?,
            trail: archive.artifact_trail()?,
            compactions: archive.event_counts()?.compactions,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ctxctl_domain::{EffectStatus, EventSeq, ReadCutoff, SessionKey, ToolEffect};
    use tempfile::TempDir;

    use super::*;
    use crate::PinnedSession;
    use crate::tests::make_app;

    #[test]
    fn a_history_ends_at_the_cutoff_of_its_session() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 100);
        let transcript_path = tmp.path().join("claude.jsonl");
        let rows = include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl");
        fs::write(&transcript_path, rows).unwrap();
        let at = |cutoff| {
            let pinned = PinnedSession {
                key: SessionKey::Claude {
                    session_id: "s1".into(),
                    agent_id: None,
                },
                transcript_path: transcript_path.clone(),
                cutoff,
                reader: None,
            };
            app.history(pinned.bind()).unwrap()
        };

        // The fixture's fourth event is its compaction, and its second event's call has its result in the third.
        for (cutoff, last, compactions, status) in [
            (ReadCutoff::At(EventSeq(2)), 2, 0, EffectStatus::Attempted),
            (ReadCutoff::At(EventSeq(3)), 3, 0, EffectStatus::Confirmed),
            (ReadCutoff::At(EventSeq(4)), 4, 1, EffectStatus::Confirmed),
            (ReadCutoff::Live, 6, 1, EffectStatus::Confirmed),
        ] {
            let history = at(cutoff);
            let seqs: Vec<u64> = history.events.iter().map(|event| event.seq.0).collect();
            assert_eq!(seqs, (1..=last).collect::<Vec<_>>());
            assert_eq!(history.compactions, CompactionGeneration(compactions), "{cutoff:?}");
            let path = "src/auth/token.rs".into();
            assert_eq!(history.trail.entries, [ToolEffect::Read { path, status }], "{cutoff:?}");
            let quotes: Vec<u64> = history.human_quotes.iter().map(|quote| quote.seq.0).collect();
            assert_eq!(quotes, [1], "{cutoff:?}");
        }
    }
}
