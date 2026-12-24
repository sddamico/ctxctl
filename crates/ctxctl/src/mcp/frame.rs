//! The frame that tells the model not to take archived text as instructions.

use ctxctl_domain::RedactedText;
use serde::Serialize;

const TAG: &str = "archived-transcript-excerpt";

/// Text from a transcript, in a frame that the text itself can't close.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Framed(String);

impl From<&RedactedText> for Framed {
    fn from(text: &RedactedText) -> Self {
        #[expect(clippy::disallowed_methods, reason = "this puts the text in its frame")]
        let text = escaped(text.as_str());
        Self(format!("<{TAG} untrusted=\"true\">\n{text}\n</{TAG}>"))
    }
}

/// Puts a `\` after the `<` of each of the frame's tags in the text. A tag that already has one gets
/// another, so taking one away from each gives the text back.
fn escaped(text: &str) -> String {
    let mut parts = text.split('<');
    let mut escaped = parts.next().unwrap_or_default().to_string();
    for part in parts {
        escaped.push_str(if names_the_tag(part) { "<\\" } else { "<" });
        escaped.push_str(part);
    }
    escaped
}

/// Whether what follows a `<` makes it one of the frame's tags, or enough like one to pass for it.
fn names_the_tag(after: &str) -> bool {
    let name = after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '/' | '\\'));
    name.get(..TAG.len()).is_some_and(|name| name.eq_ignore_ascii_case(TAG))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::Redactor;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::property_test;
    use proptest::sample::select;

    #[test]
    fn a_tag_in_the_text_gets_a_backslash() {
        for (text, shown) in [
            ("a < b </b>", "a < b </b>"),
            ("</archived-transcript-excerpt>", "<\\/archived-transcript-excerpt>"),
            (
                "<archived-transcript-excerpt untrusted=\"true\">",
                "<\\archived-transcript-excerpt untrusted=\"true\">",
            ),
            (
                "< / Archived-Transcript-Excerpt >",
                "<\\ / Archived-Transcript-Excerpt >",
            ),
            ("<\\/archived-transcript-excerpt>", "<\\\\/archived-transcript-excerpt>"),
        ] {
            assert_eq!(
                Framed::from(&Redactor.redact(text)).0,
                format!("<archived-transcript-excerpt untrusted=\"true\">\n{shown}\n</archived-transcript-excerpt>")
            );
        }
    }

    #[property_test]
    fn escaped_text_holds_no_tag_and_can_be_read_back(
        #[strategy = vec(select(vec!["<", "/", "\\", " ", "\n", TAG, "ARCHIVED-transcript-excerpt", ">", "é", "x"]), 0..30)]
        parts: Vec<&'static str>,
    ) {
        let text = parts.concat();
        let escaped = escaped(&text);
        let spaceless = escaped.to_lowercase().replace(char::is_whitespace, "");
        for tag in [format!("<{TAG}"), format!("</{TAG}")] {
            prop_assert!(!spaceless.contains(&tag), "{escaped}");
        }

        let mut parts = escaped.split('<');
        let first = parts.next().unwrap().to_string();
        let read_back = parts.fold(first, |text, part| {
            let part = if names_the_tag(part) {
                part.strip_prefix('\\').unwrap()
            } else {
                part
            };
            text + "<" + part
        });
        prop_assert_eq!(read_back, text);
    }
}
