use serde::{Deserialize, Serialize};

/// Bump whenever redaction rules change so `ctxctl-store` invalidates stale cursors and reindexes.
pub const REDACTOR_VERSION: u32 = 7;

/// Stands in for a secret.
pub const REDACTED_MARKER: &str = "[REDACTED]";

/// Whitespace as it looks inside a JSON string, which is how tool calls carry file contents and commands.
const ESCAPED_WHITESPACE: [&str; 3] = ["\\n", "\\r", "\\t"];

const BETWEEN_NAME_AND_SEPARATOR: [char; 5] = [' ', '\t', '"', '\'', '\\'];

/// Canonical redacted text. All indexing, previews, reads, and quotes operate on this type.
///
/// The frontend may only put it in a `Framed`. Clippy denies it `as_str` and `into_inner`, but can't see text
/// that is read through a trait, so this has no `Serialize`, `Display`, `Deref`, `AsRef` or `Into<String>`.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    pub fn slice_chars(&self, char_offset: usize, max_chars: usize) -> (Self, Option<usize>) {
        let end = char_offset.saturating_add(max_chars);
        let slice = self.0.chars().skip(char_offset).take(max_chars).collect();
        (Self(slice), (end < self.char_len()).then_some(end))
    }

    /// The characters from `start` up to `end`, with a `…` where the text goes on.
    #[must_use]
    pub fn excerpt(&self, start: usize, end: usize) -> Self {
        let (Self(slice), next) = self.slice_chars(start, end.saturating_sub(start));
        let before = if start > 0 { "…" } else { "" };
        let after = if next.is_some() { "…" } else { "" };
        Self(format!("{before}{slice}{after}"))
    }

    #[must_use]
    pub fn on_one_line(&self) -> Self {
        Self(self.0.replace('\n', " "))
    }
}

/// The name of a tool, a model or a media type, redacted. The model gets it without a frame, so unlike
/// `RedactedText` it can be serialized. Reading it back redacts it again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String")]
pub struct RedactedName(String);

impl From<String> for RedactedName {
    fn from(raw: String) -> Self {
        Redactor.redact_name(&raw)
    }
}

impl RedactedName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first `max_chars` characters, with a `…` for the rest.
    #[must_use]
    pub fn shortened(self, max_chars: usize) -> Self {
        match self.0.char_indices().nth(max_chars) {
            Some((end, _)) => Self(format!("{}…", self.0.get(..end).unwrap_or_default())),
            None => self,
        }
    }
}

/// Deterministic, zero-dependency secret redactor.
#[derive(Clone, Copy, Debug, Default)]
pub struct Redactor;

impl Redactor {
    pub fn redact(&self, raw: &str) -> RedactedText {
        let mut s = redact_pem_blocks(raw);
        // Before the assignment pass, which can hide the header's name in `password= Authorization: Basic ...`.
        s = redact_basic_credentials(&s);
        // Before the assignment pass, which can take a password with a `=` in it apart.
        s = redact_url_passwords(&s);
        // Before the token passes, which can hide the name of the next secret.
        s = redact_secret_assignments(&s);
        s = redact_prefixed_tokens(&s);
        s = redact_bearer_headers(&s);
        RedactedText(s)
    }

    pub fn redact_name(&self, raw: &str) -> RedactedName {
        RedactedName(self.redact(raw).0)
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
        let private_key = block
            .split_once(DASHES)
            .filter(|(label, _)| label.contains("PRIVATE KEY") || label.contains("OPENSSH PRIVATE"));
        let after_key = private_key.and_then(|(_, body)| {
            let after_footer = block.split_once(END).and_then(|(_, footer)| footer.split_once(DASHES));
            after_footer
                .map(|(_, after)| after)
                .or_else(|| strip_cut_off_key_body(body))
        });
        if let Some(after_key) = after_key {
            out.push_str(REDACTED_MARKER);
            rest = after_key;
        } else {
            out.push_str(BEGIN);
            rest = block;
        }
    }
    out.push_str(rest);
    out
}

/// What follows the key lines after a header whose END line is missing, or `None` when no key follows it.
fn strip_cut_off_key_body(body: &str) -> Option<&str> {
    let is_base64 = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=');
    let mut after_key = None;
    let mut rest = body;
    loop {
        let (_, from_run) = split_before(rest, is_base64);
        let (run, after_run) = split_before(from_run, |c| !is_base64(c));
        if run.len() >= 16 {
            after_key = Some(after_run);
        } else if run.is_empty() || !run.chars().all(|c| c.is_ascii_digit()) {
            // A short number can be a line number in front of a key line. Anything else ends the key.
            return after_key;
        }
        rest = after_run;
    }
}

/// Hides `pass` in `scheme://user:pass@host`, whatever its length, because nothing else goes there.
fn redact_url_passwords(input: &str) -> String {
    const SCHEME_END: &str = "://";

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((scheme, after)) = rest.split_once(SCHEME_END) {
        out.push_str(scheme);
        out.push_str(SCHEME_END);
        let (authority, _) = split_before(after, |c| {
            c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '`' | '\\' | '<' | '>')
        });
        let password = authority
            .rsplit_once('@')
            .and_then(|(user_info, _)| user_info.split_once(':'))
            .filter(|(_, password)| !password.is_empty() && !password.starts_with(['$', '{', '[']));
        rest = after;
        if let Some((user, password)) = password
            && let Some(after_password) = after.strip_prefix(user).and_then(|text| text.strip_prefix(':'))
        {
            out.push_str(user);
            out.push(':');
            out.push_str(REDACTED_MARKER);
            rest = after_password.strip_prefix(password).unwrap_or(after_password);
        }
    }
    out.push_str(rest);
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut at_word_start = true;
    let mut previous = None;
    while let Some(c) = rest.chars().next() {
        if at_word_start && let Some(after_token) = strip_prefixed_token(rest) {
            out.push_str(REDACTED_MARKER);
            rest = after_token;
        } else {
            out.push(c);
            rest = rest.strip_prefix(c).unwrap_or_default();
            at_word_start = !c.is_ascii_alphanumeric() || (previous == Some('\\') && matches!(c, 'n' | 'r' | 't'));
            previous = Some(c);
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
        ("ghr_", 16),
        ("ghs_", 16),
        ("ghu_", 16),
        ("github_pat_", 16),
        ("glpat-", 16),
        ("AKIA", 16),
        ("ASIA", 16),
        ("AIza", 16),
        ("xapp-", 12),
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

/// "Basic" is an ordinary word, so what follows it is hidden only when it decodes to `user:pass`, or when an
/// `Authorization` header holds what looks like an API key.
fn redact_basic_credentials(input: &str) -> String {
    const SCHEME: &str = "basic";
    const ENCODED_SPACE: &str = "%20";

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((through_scheme, after)) = split_after_ignore_ascii_case(rest, SCHEME) {
        out.push_str(through_scheme);
        rest = after;
        let from_token = after
            .strip_prefix(ENCODED_SPACE)
            .unwrap_or_else(|| after.trim_start_matches([' ', '\t']));
        let (token, after_token) = split_basic_token(from_token);
        let in_header = strip_suffix_ignore_ascii_case(through_scheme, SCHEME).is_some_and(ends_with_authorization);
        let is_api_key = || in_header && token.len() >= 16 && token.contains(|c: char| c.is_ascii_digit());
        if from_token.len() < after.len() && token.len() >= 8 && (decodes_to_user_and_password(&token) || is_api_key())
        {
            out.push_str(after.strip_suffix(from_token).unwrap_or_default());
            out.push_str(REDACTED_MARKER);
            rest = after_token;
        }
    }
    out.push_str(rest);
    out
}

/// Splits off a token and decodes the base64 characters that are percent-encoded in it.
fn split_basic_token(text: &str) -> (String, &str) {
    const PERCENT_ENCODED: [(&str, char); 3] = [("%2b", '+'), ("%2f", '/'), ("%3d", '=')];

    let mut token = String::new();
    let mut rest = text;
    loop {
        let (plain, after) = split_before(rest, |c| !is_token_char(c));
        token.push_str(plain);
        let decoded = PERCENT_ENCODED
            .iter()
            .find_map(|(encoded, c)| Some((*c, strip_prefix_ignore_ascii_case(after, encoded)?)));
        let Some((c, after_encoded)) = decoded else {
            return (token, after);
        };
        token.push(c);
        rest = after_encoded;
    }
}

/// Whether `text` ends with the header's name and what separates it from its value, in a request, JSON or code.
fn ends_with_authorization(text: &str) -> bool {
    const BETWEEN: [char; 13] = [' ', '\t', '\r', '\n', '"', '\'', '`', '\\', ':', '=', '>', ',', ']'];

    let mut name = text.trim_end_matches(BETWEEN);
    while let Some(before) = ESCAPED_WHITESPACE.iter().find_map(|escaped| name.strip_suffix(escaped)) {
        name = before.trim_end_matches(BETWEEN);
    }
    strip_suffix_ignore_ascii_case(name, "authorization").is_some()
}

fn decodes_to_user_and_password(token: &str) -> bool {
    // The shortest that pads to 8 characters. Shorter ones decode to `:` too often, as "Os.environ" does.
    const SHORTEST: usize = 6;

    let (base64, _) = split_before(token, |c| matches!(c, '=' | '.'));
    let decoded = decode_base64(base64).and_then(|bytes| String::from_utf8(bytes).ok());
    base64.len() >= SHORTEST
        && decoded.is_some_and(|text| {
            // `echo user:pass | base64` encodes the newline that echo adds.
            let credentials = text.trim_end_matches(['\r', '\n']);
            credentials.contains(':') && !credentials.contains(char::is_control)
        })
}

/// Decodes unpadded base64 in the standard or the URL-safe alphabet. Drops a last character that is cut off.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let sextets: Vec<u8> = text.bytes().map(base64_value).collect::<Option<_>>()?;
    let mut bytes = Vec::with_capacity(sextets.len());
    for group in sextets.chunks(4) {
        if let [a, b, ..] = group {
            bytes.push(a << 2 | b >> 4);
        }
        if let [_, b, c, ..] = group {
            bytes.push(b << 4 | c >> 2);
        }
        if let [_, _, c, d] = group {
            bytes.push(c << 6 | d);
        }
    }
    Some(bytes)
}

fn base64_value(digit: u8) -> Option<u8> {
    let (first, offset) = match digit {
        b'A'..=b'Z' => (b'A', 0),
        b'a'..=b'z' => (b'a', 26),
        b'0'..=b'9' => (b'0', 52),
        b'+' | b'-' => return Some(62),
        b'/' | b'_' => return Some(63),
        _ => return None,
    };
    digit.checked_sub(first)?.checked_add(offset)
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (start, rest) = text.split_at_checked(prefix.len())?;
    start.eq_ignore_ascii_case(prefix).then_some(rest)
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
        let (gap, assigned) = split_before(after, |c| !matches!(c, ' ' | '\t'));
        out.push_str(name);
        out.push_str(separator);
        out.push_str(gap);

        let opening = strip_opening_quote(assigned);
        let (value, after_value) = match opening {
            Some((escape, quote, inner)) => split_quoted(inner, quote, escape),
            None => split_unquoted(assigned),
        };
        if value.len() >= 8 && !value.starts_with(['[', '$']) && !names_next_secret(value, after_value) {
            if let Some((escape, quote, _)) = opening {
                out.push_str(escape);
                out.push(quote);
            }
            out.push_str(REDACTED_MARKER);
            rest = after_value;
        } else {
            // A value that stays can name the next secret.
            rest = assigned;
        }
    }
    out.push_str(rest);
    out
}

/// The backslashes before an opening quote, the quote, and what follows it.
fn strip_opening_quote(text: &str) -> Option<(&str, char, &str)> {
    let (escape, unescaped) = split_before(text, |c| c != '\\');
    let quote = unescaped.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    Some((escape, quote, unescaped.strip_prefix(quote)?))
}

/// Splits a quoted value from its closing quote. A quote inside the value has more backslashes than `escape`.
fn split_quoted<'a>(text: &'a str, quote: char, escape: &str) -> (&'a str, &'a str) {
    text.match_indices(quote)
        .map(|(at, _)| text.split_at(at).0)
        .find_map(|before| {
            let value = before.trim_end_matches('\\');
            let backslashes = before.strip_prefix(value)?;
            (backslashes.len() <= escape.len()).then(|| text.split_at(value.len()))
        })
        .unwrap_or((text, ""))
}

/// Splits an unquoted value from what follows it, which in a JSON string can be an escaped newline or quote.
fn split_unquoted(text: &str) -> (&str, &str) {
    let (value, _) = split_before(text, |c| {
        matches!(c, ' ' | '\t' | ',' | ';' | ')' | '}' | ']' | '"' | '\'')
    });
    let end = ESCAPED_WHITESPACE
        .iter()
        .filter_map(|escaped| value.find(escaped))
        .min()
        .unwrap_or(value.trim_end_matches('\\').len());
    let (value, after) = text.split_at(end);
    // In `password=x&token: y`, the value stops before `token`.
    match value.strip_suffix(['=', ':']).and_then(strip_secret_key) {
        Some(before_name) => text.split_at(before_name.len()),
        None => (value, after),
    }
}

/// Splits at the first `=` or `:` that follows a secret's name.
fn split_secret_assignment(text: &str) -> Option<(&str, &str, &str)> {
    text.match_indices(['=', ':']).find_map(|(at, separator)| {
        let (name, from_separator) = text.split_at(at);
        strip_secret_key(name)?;
        Some((name, separator, from_separator.strip_prefix(separator)?))
    })
}

/// In `token: "client_secret": "..."`, the first value is only the name of the secret.
fn names_next_secret(value: &str, after_value: &str) -> bool {
    let next = after_value.trim_start_matches(BETWEEN_NAME_AND_SEPARATOR);
    next.starts_with(['=', ':']) && strip_secret_key(value).is_some()
}

/// What comes before a secret's name at the end of `text`, such as `x-` in `x-api-key` or `PG` in `PGPASSWORD`.
fn strip_secret_key(text: &str) -> Option<&str> {
    // A bare `pwd` is usually a directory.
    const NAMES: [&str; 5] = ["password", "passwd", "mysql_pwd", "secret", "token"];
    const KINDS_OF_KEY: [&str; 4] = ["access", "api", "private", "secret"];

    let text = text.trim_end_matches(BETWEEN_NAME_AND_SEPARATOR);
    if let Some(kind) = strip_suffix_ignore_ascii_case(text, "key") {
        let kind = kind.strip_suffix(['_', '-']).unwrap_or(kind);
        KINDS_OF_KEY
            .iter()
            .find_map(|name| strip_suffix_ignore_ascii_case(kind, name))
    } else {
        NAMES.iter().find_map(|name| strip_suffix_ignore_ascii_case(text, name))
    }
}

fn strip_suffix_ignore_ascii_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let (before, last) = text.split_at_checked(text.len().checked_sub(suffix.len())?)?;
    last.eq_ignore_ascii_case(suffix).then_some(before)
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
            (
                r#"token: "client_secret": "hunter2hunter2""#,
                r#"token: "client_secret": "[REDACTED]""#,
            ),
            ("password=&api_key: hunter2hunter2", "password=&api_key: [REDACTED]"),
            ("Bearer access_token='hunter2hunter2'", "Bearer [REDACTED]'[REDACTED]'"),
        ] {
            assert_eq!(Redactor.redact(raw).as_str(), expected);
        }
    }

    #[test]
    fn redacts_basic_credentials() {
        for (raw, expected) in [
            // sam:hunter2hunter2
            (
                "Authorization: Basic c2FtOmh1bnRlcjJodW50ZXIy\r\nAccept: */*",
                "Authorization: Basic [REDACTED]\r\nAccept: */*",
            ),
            (
                "curl -H 'proxy-authorization:basic  c2FtOmh1bnRlcjJodW50ZXIy' https://host",
                "curl -H 'proxy-authorization:basic  [REDACTED]' https://host",
            ),
            (
                r#"{"content":"{\"Authorization\": \"Basic c2FtOmh1bnRlcjJodW50ZXIy\"}"}"#,
                r#"{"content":"{\"Authorization\": \"Basic [REDACTED]\"}"}"#,
            ),
            (
                "OTEL_EXPORTER_OTLP_HEADERS=Authorization=Basic%20c2FtOmh1bnRlcjJodW50ZXIy",
                "OTEL_EXPORTER_OTLP_HEADERS=Authorization=Basic%20[REDACTED]",
            ),
            // No header, so only what the text decodes to shows it is a credential.
            ("AUTH='Basic c2FtOmh1bnRlcjJodW50ZXIy'", "AUTH='Basic [REDACTED]'"),
            // sam:pass, sam:hunter2 and :hunter2hunter2
            ("AUTH='Basic c2FtOnBhc3M='", "AUTH='Basic [REDACTED]'"),
            ("AUTH='Basic c2FtOmh1bnRlcjI='", "AUTH='Basic [REDACTED]'"),
            ("AUTH='Basic Omh1bnRlcjJodW50ZXIy'", "AUTH='Basic [REDACTED]'"),
            // sam:>>>???hunter2 in the standard and URL-safe alphabets
            ("AUTH='Basic c2FtOj4+Pj8/P2h1bnRlcjI='", "AUTH='Basic [REDACTED]'"),
            ("AUTH='Basic c2FtOj4-Pj8_P2h1bnRlcjI'", "AUTH='Basic [REDACTED]'"),
            // What `echo sam:pass | base64` prints, with the newline that echo adds
            ("AUTH='Basic c2FtOnBhc3MK'", "AUTH='Basic [REDACTED]'"),
            // sam:>>>???hunter2 with its `+`, `/` and `=` percent-encoded
            (
                "OTEL_EXPORTER_OTLP_HEADERS=Authorization=Basic%20c2FtOj4%2BPj8%2fP2h1bnRlcjI%3D,x-team=a",
                "OTEL_EXPORTER_OTLP_HEADERS=Authorization=Basic%20[REDACTED],x-team=a",
            ),
            // An API key that isn't a user and password
            (
                r#"headers = {"Authorization": "Basic os_v2_app_hunter2hunter2"}"#,
                r#"headers = {"Authorization": "Basic [REDACTED]"}"#,
            ),
            (
                r#"request.set("Authorization", "Basic os_v2_app_hunter2hunter2")"#,
                r#"request.set("Authorization", "Basic [REDACTED]")"#,
            ),
            (
                r#"headers["Authorization"] = "Basic os_v2_app_hunter2hunter2""#,
                r#"headers["Authorization"] = "Basic [REDACTED]""#,
            ),
            (
                "request.set(\n  \"Authorization\",\n  \"Basic os_v2_app_hunter2hunter2\"\n)",
                "request.set(\n  \"Authorization\",\n  \"Basic [REDACTED]\"\n)",
            ),
            (
                r#"{"code":"set(\n\t\"Authorization\",\r\n\t\"Basic os_v2_app_hunter2hunter2\")"}"#,
                r#"{"code":"set(\n\t\"Authorization\",\r\n\t\"Basic [REDACTED]\")"}"#,
            ),
        ] {
            assert_eq!(Redactor.redact(raw).as_str(), expected);
        }
    }

    #[test]
    fn the_word_basic_does_not_hide_what_follows_it() {
        for raw in [
            "Basic authentication sends a password with every request",
            "Authorization: Basic authentication is off",
            "Authorization: Basic credentials",
            "Authorization: Basic $CREDENTIALS",
            "Authorization: Basic ${btoa(`${user}:${pass}`)}",
            "Authorization: Basic base64(user:pass)",
            "WWW-Authenticate: Basic realm=\"staging\"",
            "## Basic Overview, Basic Options and basically everything",
            "Basic Os.environ, Basic One.two.three, Basic Old.config and Basic Ok=default",
            "basic src/auth/login2.rs and basic 550e8400-e29b-41d4-a716-446655440000",
            r#"auth = "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()"#,
        ] {
            assert_eq!(Redactor.redact(raw).as_str(), raw);
        }
    }

    #[test]
    fn redacts_only_the_password_of_a_url() {
        for (raw, expected) in [
            ("postgres://sam:pw@db:5432/app", "postgres://sam:[REDACTED]@db:5432/app"),
            ("redis://:p@ss=word@cache", "redis://:[REDACTED]@cache"),
            (
                "DATABASE_URL=\"mysql://a:b@c/d\" https://sam:pw@host/",
                "DATABASE_URL=\"mysql://a:[REDACTED]@c/d\" https://sam:[REDACTED]@host/",
            ),
            ("postgres://$USER:$PASS@db", "postgres://$USER:$PASS@db"),
            ("http://localhost:3000/@me", "http://localhost:3000/@me"),
            ("ssh://git@host:22/repo", "ssh://git@host:22/repo"),
        ] {
            assert_eq!(Redactor.redact(raw).as_str(), expected);
        }
    }

    #[test]
    fn a_directory_is_not_a_password() {
        let raw = "PWD=/home/sam/project OLDPWD=/home/sam/other";
        assert_eq!(Redactor.redact(raw).as_str(), raw);
    }

    #[test]
    fn redacts_secrets_inside_json_strings() {
        for (raw, expected) in [
            (
                r#"{"content":"{\"password\": \"hunter2hunter2\", \"user\": \"sam\"}"}"#,
                r#"{"content":"{\"password\": \"[REDACTED]\", \"user\": \"sam\"}"}"#,
            ),
            (
                r#"{"content":"USER=sam\npassword=hunter2hunter2\nPORT=80"}"#,
                r#"{"content":"USER=sam\npassword=[REDACTED]\nPORT=80"}"#,
            ),
            (
                r#"{"content":"TOKEN=$T\nPASSWORD=hunter2hunter2"}"#,
                r#"{"content":"TOKEN=$T\nPASSWORD=[REDACTED]"}"#,
            ),
            (
                r#"{"content":"keys:\nghp_abcdefghijklmnopqrst\n"}"#,
                r#"{"content":"keys:\n[REDACTED]\n"}"#,
            ),
            (
                r#"{"password": "hunter2\"hunter2", "user": "sam"}"#,
                r#"{"password": "[REDACTED]", "user": "sam"}"#,
            ),
        ] {
            assert_eq!(Redactor.redact(raw).as_str(), expected);
        }
    }

    #[test]
    fn redacts_a_private_key_whose_end_is_cut_off() {
        let line = "MIIEpAIBAAKCAQEA".repeat(4);
        for (raw, expected) in [
            (
                format!("-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\n... (cut)"),
                "[REDACTED]\n... (cut)",
            ),
            (
                format!("1\t-----BEGIN PRIVATE KEY-----\n2\t{line}\n3\t{line}"),
                "1\t[REDACTED]",
            ),
            (
                "look for -----BEGIN PRIVATE KEY----- in the file".to_string(),
                "look for -----BEGIN PRIVATE KEY----- in the file",
            ),
        ] {
            assert_eq!(Redactor.redact(&raw).as_str(), expected);
        }
    }

    #[test]
    fn slice_chars_handles_multibyte_utf8() {
        let rt = Redactor.redact("héllo 🚀 world");
        let (first, next) = rt.slice_chars(0, 7);
        assert_eq!(first.as_str(), "héllo 🚀");
        assert_eq!(next, Some(7));
        let (second, end) = rt.slice_chars(7, 20);
        assert_eq!(second.as_str(), " world");
        assert_eq!(end, None);
    }
}
