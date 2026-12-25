use serde::{Deserialize, Serialize};

use crate::{EventSeq, Provenance, REDACTOR_VERSION, ReadError, RedactedName, RedactedText};

/// How a search matches. The query's punctuation never decides it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    #[default]
    Literal,
    Fts,
}

impl SearchMode {
    pub const ALL: [Self; 2] = [Self::Literal, Self::Fts];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Literal => "literal",
            Self::Fts => "fts",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub query: String,
    pub mode: SearchMode,
    pub provenance: Option<Vec<Provenance>>,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<RedactedName>,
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
    pub fn at(char_offset: usize) -> Self {
        Self {
            redactor_version: REDACTOR_VERSION,
            char_offset,
        }
    }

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
    pub tool_name: Option<RedactedName>,
    pub payload: ReadPayload,
    /// Where the page starts in the event's text.
    pub char_offset: usize,
    pub total_chars: usize,
    /// Where the event's text goes on.
    pub next_cursor: Option<ReadCursor>,
}

impl ReadPage {
    /// The page, or as much of its start as `fits`. The cursor follows, so the next page goes on where
    /// this one stops. It keeps at least one character, or a reader would never get past it.
    ///
    /// `fits` may not refuse a page and accept a longer one.
    #[must_use]
    pub fn cut_to_fit(self, fits: impl Fn(&Self) -> bool) -> Self {
        let (ReadPayload::Text { text } | ReadPayload::Truncated { preview: text, .. }) = &self.payload else {
            return self;
        };
        if fits(&self) {
            return self;
        }
        let (mut fitting, mut too_long) = (1_usize, text.char_len());
        while fitting.saturating_add(1) < too_long {
            let chars = fitting.midpoint(too_long);
            if fits(&self.first_chars(chars)) {
                fitting = chars;
            } else {
                too_long = chars;
            }
        }
        self.first_chars(fitting)
    }

    fn first_chars(&self, chars: usize) -> Self {
        let mut page = self.clone();
        if let ReadPayload::Text { text } | ReadPayload::Truncated { preview: text, .. } = &mut page.payload {
            let (start, cut_at) = text.slice_chars(0, chars);
            *text = start;
            if let Some(cut_at) = cut_at {
                page.next_cursor = Some(ReadCursor::at(self.char_offset.saturating_add(cut_at)));
            }
        }
        page
    }
}

/// The part of an event that one read returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadPayload {
    Text {
        text: RedactedText,
    },
    Image {
        media_type: Option<RedactedName>,
    },
    /// The harness kept only the start of the event.
    Truncated {
        preview: RedactedText,
        original_bytes: Option<u64>,
    },
}

/// One event of a session's history, with all of its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchivedEvent {
    pub seq: EventSeq,
    pub provenance: Provenance,
    pub text: RedactedText,
    pub is_compaction_boundary: bool,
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

impl InspectDetail {
    pub const ALL: [Self; 4] = [Self::Summary, Self::Turns, Self::Largest, Self::Trail];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Turns => "turns",
            Self::Largest => "largest",
            Self::Trail => "trail",
        }
    }
}

/// The rows of a transcript that its archive has nothing of, though they may hold something.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SkippedRows {
    /// The types of row that the parser doesn't know, the most frequent first.
    pub unrecognized: Vec<UnrecognizedRows>,
    /// Unrecognized rows of the types that came after the archive had as many as it lists.
    pub other_unrecognized: u64,
    /// Rows that aren't JSON objects.
    pub invalid: u64,
}

impl SkippedRows {
    pub fn is_empty(&self) -> bool {
        self.all_unrecognized() == 0 && self.invalid == 0
    }

    pub fn all_unrecognized(&self) -> u64 {
        let listed = self.unrecognized.iter().map(|rows| rows.rows).sum::<u64>();
        listed.saturating_add(self.other_unrecognized)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnrecognizedRows {
    /// Empty if the rows have no type.
    pub kind: RedactedName,
    pub rows: u64,
}

/// One event in a list of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSummary {
    pub event_seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<RedactedName>,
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
