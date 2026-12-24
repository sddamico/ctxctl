use serde::{Deserialize, Serialize};

use crate::{EventSeq, Provenance, ReadCutoff, ReadError, RedactedText};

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<RedactedText>,
    pub snippet: RedactedText,
    pub redacted_char_len: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    /// Events that match in the index, but that the transcript no longer gives back.
    pub unreadable: usize,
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
            return Err(ReadError::StaleCursor);
        }
        let char_offset: usize = off.parse().ok().ok_or(ReadError::InvalidCursor)?;
        Ok(Self {
            redactor_version,
            char_offset,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadPage {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<RedactedText>,
    pub payload: ReadPayload,
    pub total_chars: usize,
    pub next_cursor: Option<String>,
}

/// The part of an event that one read returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadPayload {
    Text {
        text: RedactedText,
    },
    Image {
        media_type: Option<RedactedText>,
    },
    /// The harness kept only the start of the event.
    Truncated {
        preview: RedactedText,
        original_bytes: Option<u64>,
    },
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

/// One event in a list of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSummary {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<RedactedText>,
    pub est_tokens: u64,
    pub preview: EventPreview,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventPreview {
    /// How the event starts, on one line.
    Text(RedactedText),
    /// The transcript is gone, or no longer has the event where it was indexed.
    SourceUnavailable,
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
        assert_eq!(ReadCursor::decode(&encoded, 2), Err(ReadError::StaleCursor));
    }
}
