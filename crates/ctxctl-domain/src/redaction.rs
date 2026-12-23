use serde::{Deserialize, Serialize};

/// Bump whenever redaction rules change so `ctxctl-store` invalidates stale cursors and reindexes.
pub const REDACTOR_VERSION: u32 = 2;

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
        let byte_at = |char_idx: usize| self.0.char_indices().nth(char_idx).map_or(self.0.len(), |(at, _)| at);
        let end_char = char_offset.saturating_add(max_chars).min(total);
        let slice = self.0.get(byte_at(char_offset)..byte_at(end_char)).unwrap_or_default();
        (slice, (end_char < total).then_some(end_char))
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

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=')
}

/// Splits `text` before the first character that matches, or after all of it when none does.
fn split_before(text: &str, matches: impl Fn(char) -> bool) -> (&str, &str) {
    text.split_at(text.find(matches).unwrap_or(text.len()))
}

fn redact_pem_blocks(input: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    const DASHES: &str = "-----";

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((before, block)) = rest.split_once(BEGIN) {
        out.push_str(before);
        let is_private = block
            .split_once(DASHES)
            .is_some_and(|(label, _)| label.contains("PRIVATE KEY") || label.contains("OPENSSH PRIVATE"));
        if is_private
            && let Some((_, end)) = block.split_once(END)
            && let Some((_, after_block)) = end.split_once(DASHES)
        {
            out.push_str(REDACTED_MARKER);
            rest = after_block;
        } else {
            out.push_str(BEGIN);
            rest = block;
        }
    }
    out.push_str(rest);
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut at_word_start = true;
    while let Some(c) = rest.chars().next() {
        if at_word_start && let Some(after_token) = strip_prefixed_token(rest) {
            out.push_str(REDACTED_MARKER);
            rest = after_token;
        } else {
            out.push(c);
            rest = rest.strip_prefix(c).unwrap_or_default();
            at_word_start = !c.is_ascii_alphanumeric();
        }
    }
    out
}

fn strip_prefixed_token(text: &str) -> Option<&str> {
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

    PREFIXES.iter().find_map(|&(prefix, min_len)| {
        let (token, after) = split_before(text.strip_prefix(prefix)?, |c| !is_token_char(c));
        (token.len() >= min_len).then_some(after)
    })
}

fn redact_bearer_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((through_scheme, after)) = split_after_ignore_ascii_case(rest, "bearer ") {
        out.push_str(through_scheme);
        let (token, after_token) = split_before(after, |c| !is_token_char(c));
        if token.len() >= 12 {
            out.push_str(REDACTED_MARKER);
            rest = after_token;
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn split_after_ignore_ascii_case<'a>(text: &'a str, needle: &str) -> Option<(&'a str, &'a str)> {
    let at = text
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))?;
    text.split_at_checked(at.checked_add(needle.len())?)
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
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some((name, separator, after)) = split_secret_assignment(rest) {
        let (gap, value) = split_before(after, |c| !matches!(c, ' ' | '\t'));
        out.push_str(name);
        out.push_str(separator);
        out.push_str(gap);

        let mut inner = value.chars();
        let (value, after_value) = match inner.next() {
            Some(quote @ ('"' | '\'')) => {
                out.push(quote);
                split_before(inner.as_str(), |c| c == quote)
            }
            _ => split_before(value, |c| {
                matches!(c, ' ' | '\t' | ',' | ';' | ')' | '}' | ']' | '"' | '\'')
            }),
        };
        if value.len() >= 8 && !value.starts_with(['[', '$']) {
            out.push_str(REDACTED_MARKER);
        } else {
            out.push_str(value);
        }
        rest = after_value;
    }
    out.push_str(rest);
    out
}

/// Splits at the first `=` or `:` that follows a secret's name.
fn split_secret_assignment(text: &str) -> Option<(&str, &str, &str)> {
    text.match_indices(['=', ':']).find_map(|(at, separator)| {
        let (name, from_separator) = text.split_at(at);
        if !ends_with_secret_key(name) {
            return None;
        }
        Some((name, separator, from_separator.strip_prefix(separator)?))
    })
}

fn ends_with_secret_key(name: &str) -> bool {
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

    let name = name.trim_end_matches([' ', '\t', '"', '\'']);
    SECRET_KEYS.iter().any(|key| {
        name.len()
            .checked_sub(key.len())
            .and_then(|at| name.split_at_checked(at))
            .is_some_and(|(before, last)| {
                last.eq_ignore_ascii_case(key) && !before.ends_with(|c: char| c.is_ascii_alphanumeric())
            })
    })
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
    fn redacts_every_secret_on_a_line_that_names_it_more_than_once() {
        for (raw, expected) in [
            (
                "TOKEN_FILE=/run/t token=hunter2hunter2",
                "TOKEN_FILE=/run/t token=[REDACTED]",
            ),
            ("mytoken=x token=hunter2hunter2", "mytoken=x token=[REDACTED]"),
            (
                "your token is token: hunter2hunter2, password='correct horse' ok",
                "your token is token: [REDACTED], password='[REDACTED]' ok",
            ),
        ] {
            assert_eq!(Redactor.redact(raw).as_str(), expected);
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
