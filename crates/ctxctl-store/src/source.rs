//! Reads transcripts: the one path from their text to `RedactedText`, and what shows that a file is still the one indexed.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ctxctl_domain::{EventPayload, Harness, ReadError, RedactedText, Redactor};
use ctxctl_transcript::parse_line;

use crate::StoreError;

/// Single canonical redacted read path: reads exact raw span from source transcript, parses, and redacts.
pub(crate) fn read_redacted_event(
    transcript_path: &Path,
    harness: Harness,
    source_offset: u64,
    source_len: u64,
) -> Result<(RedactedText, EventPayload), StoreError> {
    let parsed = read_source_line(transcript_path, source_offset, source_len)
        .and_then(|line| parse_line(harness, &line).ok().flatten())
        .ok_or(ReadError::SourceUnavailable)?;
    let redactor = Redactor;
    let text = redactor.redact(&parsed.text_for_index);
    let payload = match parsed.payload {
        EventPayload::Text { .. } => EventPayload::Text {
            text: text.as_str().to_string(),
        },
        EventPayload::Truncated {
            preview,
            original_bytes,
        } => EventPayload::Truncated {
            preview: redactor.redact(&preview).into_inner(),
            original_bytes,
        },
        other @ (EventPayload::Image { .. } | EventPayload::Binary { .. } | EventPayload::Unknown { .. }) => other,
    };
    Ok((text, payload))
}

fn read_source_line(transcript_path: &Path, offset: u64, len: u64) -> Option<String> {
    let mut file = File::open(transcript_path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut line = String::new();
    file.take(len).read_to_string(&mut line).ok()?;
    (line.len() as u64 == len).then_some(line)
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
