use serde::{Deserialize, Serialize};

use crate::{
    ArtifactTrail, CompactionGeneration, CompactionLimit, EventPayload, EventSeq, Provenance, ReadCutoff, ReadError,
    RedactedText, TrailOmitted, UsageSnapshot, WorkspaceSnapshot,
};

/// Explicit search mode (no punctuation auto-sniffing).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Literal,
    Fts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub query: String,
    pub mode: SearchMode,
    pub provenance: Option<Vec<Provenance>>,
    pub limit: usize,
    pub cutoff: ReadCutoff,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<String>,
    pub snippet: String,
    pub redacted_char_len: usize,
}

/// Opaque redacted-character pagination cursor carrying the redactor version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadCursor {
    pub redactor_version: u32,
    pub char_offset: usize,
}

impl ReadCursor {
    pub fn encode(self) -> String {
        format!("v{}:{}", self.redactor_version, self.char_offset)
    }

    pub fn decode(raw: &str, expected_version: u32) -> Result<Self, ReadError> {
        let rest = raw.strip_prefix('v').ok_or(ReadError::InvalidCursor)?;
        let (ver, off) = rest.split_once(':').ok_or(ReadError::InvalidCursor)?;
        let redactor_version: u32 = ver.parse().ok().ok_or(ReadError::InvalidCursor)?;
        if redactor_version != expected_version {
            return Err(ReadError::InvalidCursor);
        }
        let char_offset: usize = off.parse().ok().ok_or(ReadError::InvalidCursor)?;
        Ok(Self {
            redactor_version,
            char_offset,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadPage {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<String>,
    pub payload: EventPayload,
    pub total_chars: usize,
    pub next_cursor: Option<String>,
}

/// What the human said in one event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HumanQuote {
    pub seq: EventSeq,
    pub text: RedactedText,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InspectDetail {
    Summary,
    Turns,
    #[default]
    Largest,
    Trail,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectEventItem {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<String>,
    pub est_tokens: u64,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InspectReport {
    pub indexed_through: Option<EventSeq>,
    pub total_events: usize,
    pub compaction_generation: CompactionGeneration,
    pub model: Option<String>,
    pub last_usage: Option<UsageSnapshot>,
    pub context_window: Option<u64>,
    /// Left out if the window is smaller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_limit: Option<CompactionLimit>,
    pub estimated_active_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub items: Vec<InspectEventItem>,
    pub artifact_trail: Option<ArtifactTrail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trail_omitted: Option<TrailOmitted>,
    pub workspace_snapshot: Option<WorkspaceSnapshot>,
}

impl InspectReport {
    /// Leave out trail entries until the report's JSON is at most `max_bytes`, and count them in
    /// `trail_omitted`. Everything else in the report stays, whatever its size.
    pub fn fit_trail(&mut self, max_bytes: usize) {
        if json_bytes(self) <= max_bytes {
            return;
        }
        let Some(trail) = self.artifact_trail.replace(ArtifactTrail::default()) else {
            return;
        };
        let already_omitted = self.trail_omitted.unwrap_or_default();
        // Counts as long as they can get, so the final ones take no more room than this.
        let (_, all) = trail.bounded(0, 0, 0);
        self.trail_omitted = Some(already_omitted.plus(all));

        let left = max_bytes.saturating_sub(json_bytes(self));
        let (fitting, omitted) = trail.bounded_by_cost(left, |eff| json_bytes(eff).saturating_add(1));
        self.artifact_trail = Some(fitting);
        self.trail_omitted = Some(already_omitted.plus(omitted));
    }
}

fn json_bytes(value: &impl Serialize) -> usize {
    serde_json::to_string(value).map_or(0, |json| json.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_rejects_stale_redactor_version() {
        let cur = ReadCursor {
            redactor_version: 1,
            char_offset: 4000,
        };
        let encoded = cur.encode();
        assert_eq!(ReadCursor::decode(&encoded, 1), Ok(cur));
        assert_eq!(ReadCursor::decode(&encoded, 2), Err(ReadError::InvalidCursor));
    }
}
