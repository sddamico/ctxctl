use serde::{Deserialize, Serialize};

/// Bump whenever redaction rules change so `ctxctl-store` invalidates stale cursors and reindexes.
pub const REDACTOR_VERSION: u32 = 1;

const REDACTED_MARKER: &str = "[REDACTED]";

/// Canonical redacted text. All indexing, previews, reads, and quotes operate on this type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedText(String);

impl RedactedText {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    pub fn char_len(&self) -> usize {
        self.0.chars().count()
    }

    /// Slice by redacted character offset and max character length (UTF-8 safe).
    pub fn slice_chars(&self, char_offset: usize, max_chars: usize) -> (&str, Option<usize>) {
        let total = self.char_len();
        if char_offset >= total {
            return ("", None);
        }
        let start_byte = self
            .0
            .char_indices()
            .nth(char_offset)
            .map(|(idx, _)| idx)
            .unwrap_or(self.0.len());
        let end_char = char_offset.saturating_add(max_chars).min(total);
        let end_byte = if end_char >= total {
            self.0.len()
        } else {
            self.0
                .char_indices()
                .nth(end_char)
                .map(|(idx, _)| idx)
                .unwrap_or(self.0.len())
        };
        let next = (end_char < total).then_some(end_char);
        (&self.0[start_byte..end_byte], next)
    }

    /// Wrap redacted text in an explicit untrusted-data envelope for MCP responses.
    pub fn wrap_untrusted(&self) -> String {
        format!(
            "<archived-transcript-excerpt untrusted=\"true\">\n{}\n</archived-transcript-excerpt>",
            self.0
        )
    }
}

/// Deterministic, zero-dependency secret redactor.
#[derive(Clone, Copy, Debug, Default)]
pub struct Redactor;

impl Redactor {
    pub fn redact(&self, raw: &str) -> RedactedText {
        let mut s = redact_pem_blocks(raw);
        s = redact_prefixed_tokens(&s);
        s = redact_bearer_headers(&s);
        s = redact_secret_assignments(&s);
        RedactedText(s)
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("-----BEGIN ") {
        out.push_str(&rest[..start]);
        let after_begin = &rest[start..];
        let Some(header_end) = after_begin.find("-----") else {
            out.push_str(after_begin);
            return out;
        };
        let after_first = &after_begin[header_end + 5..];
        let Some(second_marker) = after_first.find("-----") else {
            out.push_str(after_begin);
            return out;
        };
        let label = &after_begin[11..header_end + 5 + second_marker];
        let is_private = label.contains("PRIVATE KEY") || label.contains("OPENSSH PRIVATE");
        if is_private
            && let Some(end_idx) = after_begin.find("-----END ")
            && let Some(close) = after_begin[end_idx + 9..].find("-----")
        {
            out.push_str(REDACTED_MARKER);
            rest = &after_begin[end_idx + 9 + close + 5..];
            continue;
        }
        let advance = header_end + 5;
        out.push_str(&after_begin[..advance]);
        rest = &after_begin[advance..];
    }
    out.push_str(rest);
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk-", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghs_", 16),
        ("github_pat_", 16),
        ("AKIA", 16),
        ("AIza", 16),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("xoxr-", 12),
        ("xoxs-", 12),
        ("BEARER_", 12),
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let mut matched = None;
        if prev_boundary {
            for &(prefix, min_rest) in PREFIXES {
                if input[i..].starts_with(prefix) {
                    let mut end = i + prefix.len();
                    while end < bytes.len() && is_token_char(bytes[end]) {
                        end += 1;
                    }
                    if end - (i + prefix.len()) >= min_rest {
                        matched = Some(end);
                        break;
                    }
                }
            }
        }
        if let Some(end) = matched {
            out.push_str(REDACTED_MARKER);
            i = end;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_bearer_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = find_ascii_case_insensitive(rest, "bearer ") {
        out.push_str(&rest[..idx + 7]);
        let after = &rest[idx + 7..];
        let bytes = after.as_bytes();
        let mut end = 0;
        while end < bytes.len() && is_token_char(bytes[end]) {
            end += 1;
        }
        if end >= 12 {
            out.push_str(REDACTED_MARKER);
            rest = &after[end..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_secret_assignments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (line_idx, line) in input.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        out.push_str(&redact_assignments_in_line(line));
    }
    out
}

fn redact_assignments_in_line(line: &str) -> String {
    const SECRET_KEYS: &[&str] = &[
        "api_key",
        "apikey",
        "secret_key",
        "access_token",
        "auth_token",
        "refresh_token",
        "password",
        "passwd",
        "private_key",
        "client_secret",
        "token",
        "secret",
    ];

    let lower = line.to_ascii_lowercase();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while pos < line.len() {
        let mut best: Option<(usize, usize)> = None;
        for &key in SECRET_KEYS {
            if let Some(rel) = lower[pos..].find(key) {
                let start = pos + rel;
                let end = start + key.len();
                let before_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
                if !before_ok {
                    continue;
                }
                let after = &line[end..];
                let trimmed = after.trim_start_matches([' ', '\t', '"', '\'']);
                if let Some(after_sep) = trimmed.strip_prefix('=').or_else(|| trimmed.strip_prefix(':')) {
                    let sep_offset = line.len() - after_sep.len();
                    if best.is_none_or(|(b_start, _)| start < b_start) {
                        best = Some((start, sep_offset));
                    }
                }
            }
        }
        let Some((_, val_start)) = best else {
            out.push_str(&line[pos..]);
            break;
        };
        let after_sep = &line[val_start..];
        let ws_len = after_sep.len() - after_sep.trim_start_matches([' ', '\t']).len();
        let val_slice = &after_sep[ws_len..];
        let (quote, inner) = if let Some(rest) = val_slice.strip_prefix('"') {
            (Some('"'), rest)
        } else if let Some(rest) = val_slice.strip_prefix('\'') {
            (Some('\''), rest)
        } else {
            (None, val_slice)
        };
        let val_len = match quote {
            Some(q) => inner.find(q).unwrap_or(inner.len()),
            None => inner
                .bytes()
                .take_while(|b| !matches!(b, b' ' | b'\t' | b',' | b';' | b')' | b'}' | b']' | b'"' | b'\''))
                .count(),
        };
        let value = &inner[..val_len];
        let value_abs_start = val_start + ws_len + usize::from(quote.is_some());
        let value_abs_end = value_abs_start + val_len;
        if val_len >= 8 && !value.starts_with('[') && !value.starts_with('$') {
            out.push_str(&line[pos..value_abs_start]);
            out.push_str(REDACTED_MARKER);
            pos = value_abs_end;
        } else {
            let next = if value_abs_end > pos {
                value_abs_end
            } else if val_start < line.len() {
                val_start + line[val_start..].chars().next().map_or(0, char::len_utf8)
            } else {
                line.len()
            };
            out.push_str(&line[pos..next]);
            pos = next;
        }
    }
    out
}

fn find_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    for i in 0..=h.len() - n.len() {
        if h[i..i + n.len()]
            .iter()
            .zip(n.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_bearer_pem_and_assignments() {
        let raw = concat!(
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abcdef123456\n",
            "key=sk-ant-api03-abcdefghijklmnopqrstuvwxyz\n",
            "api_key=\"AIzaDemoFakeKey00000000000\"\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n",
            "normal path src/auth/token.rs:88 stays intact"
        );
        let redacted = Redactor.redact(raw);
        let s = redacted.as_str();
        assert!(!s.contains("eyJhbGciOi"));
        assert!(!s.contains("sk-ant-"));
        assert!(!s.contains("AIzaDemoFakeKey"));
        assert!(!s.contains("MIIEpAIBAAKCAQEA"));
        assert!(s.contains("src/auth/token.rs:88 stays intact"));
    }

    #[test]
    fn redacts_empty_and_multibyte_assignments_without_panicking() {
        for edge in ["token=", "api_key:", "secret=🚀", "password=\"\"", "token=abc"] {
            let r = Redactor.redact(edge);
            assert_eq!(r.as_str(), edge);
        }
    }

    #[test]
    fn slice_chars_handles_multibyte_utf8() {
        let rt = Redactor.redact("héllo 🚀 world");
        let (first, next) = rt.slice_chars(0, 7);
        assert_eq!(first, "héllo 🚀");
        assert_eq!(next, Some(7));
        let (second, end) = rt.slice_chars(7, 20);
        assert_eq!(second, " world");
        assert_eq!(end, None);
    }
}
