//! Reads transcripts: the one path from their text to `RedactedText`, and what shows that a file is still the one indexed.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ctxctl_domain::{EventSeq, Harness, ReadError, RedactedName, RedactedText, Redactor, UnreadableCause};
use ctxctl_transcript::{EventPayload, ParseOutcome, ParsedEvent, codex_session_cwd, parse_line};

use crate::{SessionRecord, StoreError};

/// What an event is, besides its text.
pub(crate) enum EventKind {
    Text,
    Image { media_type: Option<RedactedName> },
    Truncated { original_bytes: Option<u64> },
}

/// Single canonical redacted read path: reads exact raw span from source transcript, parses, and redacts.
pub(crate) fn read_redacted_event(
    session: &SessionRecord,
    seq: EventSeq,
    source_offset: u64,
    source_len: u64,
) -> Result<(RedactedText, EventKind), ReadError> {
    let unreadable = |cause| ReadError::Unreadable { seq, cause };
    let file = File::open(&session.transcript_path).ok();
    let file = file.ok_or(unreadable(UnreadableCause::TranscriptUnavailable))?;
    let event = parse_event_at(file, source_offset, source_len, session.harness)
        .ok_or(unreadable(UnreadableCause::TranscriptChanged))?;
    let kind = match event.payload {
        EventPayload::Text => EventKind::Text,
        EventPayload::Image { media_type } => EventKind::Image {
            media_type: redact_name(media_type),
        },
        EventPayload::Truncated { original_bytes } => EventKind::Truncated { original_bytes },
    };
    Ok((Redactor.redact(&event.text), kind))
}

/// Where a rollout's first row says that its session started.
pub fn codex_cwd(rollout: &Path) -> Option<RedactedName> {
    let mut first_row = String::new();
    BufReader::new(File::open(rollout).ok()?)
        .read_line(&mut first_row)
        .ok()?;
    redact_name(codex_session_cwd(&first_row))
}

/// The archive stores a tool's and a model's name as the transcript gives it.
pub(crate) fn redact_name(name: Option<String>) -> Option<RedactedName> {
    name.map(|name| Redactor.redact_name(&name))
}

fn parse_event_at(mut file: File, offset: u64, len: u64, harness: Harness) -> Option<ParsedEvent> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut line = String::new();
    file.take(len).read_to_string(&mut line).ok()?;
    if line.len() as u64 != len {
        return None;
    }
    match parse_line(harness, &line) {
        Ok(ParseOutcome::Event(event, _)) => Some(event),
        Ok(ParseOutcome::Facts(_) | ParseOutcome::Bookkeeping | ParseOutcome::Unrecognized { .. }) | Err(_) => None,
    }
}

pub(crate) fn hash_prefix_before_offset(path: &Path, offset: u64) -> Result<String, StoreError> {
    if offset == 0 {
        return Ok("0".to_string());
    }
    let mut file = File::open(path)?;
    let mut hash = 0xcbf29ce484222325u64;
    // Hash head (up to 512 bytes) and tail before offset (up to 512 bytes) to detect rewrites/forks quickly.
    let head_len = offset.min(512) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head)?;
    hash = fnv1a64_update(hash, &head);

    if offset > 512 {
        let tail_start = offset.saturating_sub(512);
        file.seek(SeekFrom::Start(tail_start))?;
        let mut tail = [0u8; 512];
        file.read_exact(&mut tail)?;
        hash = fnv1a64_update(hash, &tail);
    }
    Ok(format!("{hash:016x}"))
}

pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_update(0xcbf29ce484222325, bytes)
}

fn fnv1a64_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(unix)]
pub(crate) fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
pub(crate) fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}
