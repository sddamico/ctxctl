use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ctxctl_domain::Harness;
use serde_json::{Map, Value};

use super::capture::Capture;

const EXAMPLES: usize = 8;
const REDACTED: &str = "[REDACTED]";

/// What two builds disagree on for one transcript.
#[derive(Debug, Default)]
pub struct Comparison {
    pub events: usize,
    pub changes: Vec<Change>,
    /// The archive would hold something else, but its versions are the same, so nobody's gets rebuilt.
    pub stale: bool,
}

/// One difference. `detail` is masked: it shows the shape of private text, never its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub kind: String,
    pub detail: String,
    pub offset: Option<u64>,
}

pub fn compare(old: &Capture, new: &Capture) -> Comparison {
    let mut stored = Vec::new();
    let offsets: BTreeSet<u64> = old.events.keys().chain(new.events.keys()).copied().collect();
    for &offset in &offsets {
        let mut push = |kind: String, detail: String| {
            stored.push(Change {
                kind,
                detail,
                offset: Some(offset),
            });
        };
        match (old.events.get(&offset), new.events.get(&offset)) {
            (Some(old), Some(new)) => {
                if old.text != new.text {
                    push(
                        text_change(&old.text, &new.text).into(),
                        mask_change(&old.text, &new.text),
                    );
                }
                for (column, detail) in changed_fields(&old.stored, &new.stored) {
                    // Both follow from the text.
                    if old.text == new.text || !["est_tokens", "redacted_char_len"].contains(&column.as_str()) {
                        push(format!("event {column}"), detail);
                    }
                }
            }
            (Some(old), None) => push("event only in old".into(), describe(&old.stored)),
            (None, Some(new)) => push("event only in new".into(), describe(&new.stored)),
            (None, None) => {}
        }
    }
    let whole = |kind: &str, (field, detail): (String, String)| Change {
        kind: format!("{kind} {field}"),
        detail,
        offset: None,
    };
    stored.extend(
        changed_fields(&old.session, &new.session)
            .into_iter()
            .map(|field| whole("session", field)),
    );
    let stale = !stored.is_empty() && old.versions == new.versions;

    let mut changes = stored;
    if let (Value::Object(old), Value::Object(new)) = (&old.summary, &new.summary) {
        changes.extend(
            changed_fields(old, new)
                .into_iter()
                .map(|field| whole("inspect", field)),
        );
    }
    if old.trail != new.trail {
        changes.push(whole("inspect", ("trail".into(), value_change(&old.trail, &new.trail))));
    }
    Comparison {
        events: offsets.len(),
        changes,
        stale,
    }
}

/// Compares only the fields both have, so a new column isn't a difference in every row.
fn changed_fields(old: &Map<String, Value>, new: &Map<String, Value>) -> Vec<(String, String)> {
    old.iter()
        .filter_map(|(field, old)| {
            let new = new.get(field).filter(|new| *new != old)?;
            let detail = if is_own_word(field) {
                format!("{old} -> {new}")
            } else {
                value_change(old, new)
            };
            Some((field.clone(), detail))
        })
        .collect()
}

/// Fields that hold ctxctl's own words or the name of a tool or model, and nothing the user wrote.
fn is_own_word(field: &str) -> bool {
    ["kind", "status", "provenance", "payload_kind", "tool_name", "model"].contains(&field)
}

fn text_change(old: &str, new: &str) -> &'static str {
    let count = |text: &str| text.matches(REDACTED).count();
    match count(new).cmp(&count(old)) {
        std::cmp::Ordering::Greater => "text redacted more",
        std::cmp::Ordering::Less => "text redacted less",
        std::cmp::Ordering::Equal => "text changed",
    }
}

fn describe(stored: &Map<String, Value>) -> String {
    ["provenance", "payload_kind"]
        .iter()
        .filter_map(|field| stored.get(*field)?.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Goes down to the part that changed. For lists, that is the entries that one side lacks.
fn value_change(old: &Value, new: &Value) -> String {
    match (old, new) {
        (Value::String(old), Value::String(new)) => mask_change(old, new),
        (Value::Array(old), Value::Array(new)) => list_change(old, new),
        (Value::Object(old), Value::Object(new)) => {
            let fields = changed_fields(old, new).into_iter();
            fields
                .map(|(f, detail)| format!("{f}: {detail}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
        _ => format!("{} -> {}", mask_value(old), mask_value(new)),
    }
}

fn list_change(old: &[Value], new: &[Value]) -> String {
    const SHOWN: usize = 3;

    let lacking = |these: &[Value], others: &[Value]| -> Vec<Value> {
        these.iter().filter(|entry| !others.contains(entry)).cloned().collect()
    };
    let (gone, added) = (lacking(old, new), lacking(new, old));
    let changed: Vec<String> = if gone.len() == added.len() {
        gone.iter()
            .zip(&added)
            .map(|(old, new)| value_change(old, new))
            .collect()
    } else {
        let signed = |sign, entries: &[Value]| -> Vec<String> {
            entries
                .iter()
                .map(|entry| format!("{sign}{}", mask_value(entry)))
                .collect()
        };
        [signed('-', &gone), signed('+', &added)].concat()
    };
    if changed.is_empty() {
        return "same entries in another order or number".into();
    }
    changed.into_iter().take(SHOWN).collect::<Vec<_>>().join("; ")
}

fn mask_value(value: &Value) -> String {
    fn masked(value: &Value, own_word: bool) -> Value {
        match value {
            Value::String(text) if !own_word => shorten(&mask(text)).into(),
            Value::Array(list) => list.iter().map(|item| masked(item, false)).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| (name.clone(), masked(value, is_own_word(name))))
                .collect(),
            other @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => other.clone(),
        }
    }
    masked(value, false).to_string()
}

/// The part that changed, with a little of the text around it.
fn mask_change(old: &str, new: &str) -> String {
    const AROUND: usize = 24;

    let old: Vec<char> = old.chars().collect();
    let new: Vec<char> = new.chars().collect();
    let shorter = old.len().min(new.len());
    let before = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let after = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(shorter.saturating_sub(before))
        .take_while(|(a, b)| a == b)
        .count();
    let part = |text: &[char]| {
        let from = before.saturating_sub(AROUND);
        let to = text.len().saturating_sub(after).saturating_add(AROUND).min(text.len());
        shorten(&mask(
            &text.get(from..to).unwrap_or_default().iter().collect::<String>(),
        ))
    };
    format!("{} -> {}", part(&old), part(&new))
}

fn shorten(text: &str) -> String {
    const MAX: usize = 90;

    match text.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", text.get(..end).unwrap_or_default()),
        None => text.into(),
    }
}

/// Letters become `a` or `A` and digits become `9`, which leaves enough to see why a rule matched.
fn mask(text: &str) -> String {
    let hide = |c: char| match c {
        c if c.is_uppercase() => 'A',
        c if c.is_alphabetic() => 'a',
        c if c.is_numeric() => '9',
        '\n' => '⏎',
        c if c.is_ascii() => c,
        _ => '?',
    };
    text.split(REDACTED)
        .map(|part| part.chars().map(hide).collect::<String>())
        .collect::<Vec<_>>()
        .join(REDACTED)
}

/// Every difference found, by harness and kind.
#[derive(Default)]
pub struct Tally {
    harnesses: BTreeMap<&'static str, HarnessTally>,
}

#[derive(Default)]
struct HarnessTally {
    transcripts: usize,
    events: usize,
    kinds: BTreeMap<String, KindTally>,
    stale: Vec<String>,
    failed: BTreeMap<String, Vec<String>>,
}

#[derive(Default)]
struct KindTally {
    changes: usize,
    transcripts: BTreeSet<String>,
    /// How often each masked change occurs, and one place to find it.
    details: BTreeMap<String, (usize, String)>,
}

impl Tally {
    pub fn add(&mut self, harness: Harness, transcript: &str, found: Result<Comparison, String>) {
        let tally = self.harnesses.entry(harness.as_str()).or_default();
        tally.transcripts = tally.transcripts.saturating_add(1);
        let found = match found {
            Ok(found) => found,
            Err(reason) => {
                tally.failed.entry(reason).or_default().push(transcript.into());
                return;
            }
        };
        tally.events = tally.events.saturating_add(found.events);
        if found.stale {
            tally.stale.push(transcript.into());
        }
        for change in found.changes {
            let kind = tally.kinds.entry(change.kind).or_default();
            kind.changes = kind.changes.saturating_add(1);
            kind.transcripts.insert(transcript.into());
            let place = match change.offset {
                Some(offset) => format!("{transcript} at byte {offset}"),
                None => transcript.into(),
            };
            let (count, _) = kind.details.entry(change.detail).or_insert((0, place));
            *count = count.saturating_add(1);
        }
    }

    pub fn verdict(&self) -> Result<(), String> {
        let count = |of: fn(&HarnessTally) -> usize| self.harnesses.values().map(of).sum::<usize>();
        let failed = count(|t| t.failed.values().map(Vec::len).sum());
        let stale = count(|t| t.stale.len());
        if failed > 0 {
            return Err(format!("{failed} transcripts couldn't be compared"));
        }
        if stale > 0 {
            return Err(format!(
                "{stale} archives would change, but none of the schema, parser and redactor versions was raised, \
                 so existing ones won't be rebuilt"
            ));
        }
        Ok(())
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (harness, tally) in &self.harnesses {
            writeln!(
                f,
                "{harness}: {} transcripts, {} events",
                tally.transcripts, tally.events
            )?;
            for (reason, transcripts) in &tally.failed {
                let example = transcripts.first().map_or("", String::as_str);
                writeln!(f, "  failed: {} ({reason}), such as {example}", transcripts.len())?;
            }
            if let Some(example) = tally.stale.first() {
                writeln!(
                    f,
                    "  changed without a new version: {}, such as {example}",
                    tally.stale.len()
                )?;
            }
            for (name, kind) in &tally.kinds {
                writeln!(
                    f,
                    "  {name}: {} in {} transcripts",
                    kind.changes,
                    kind.transcripts.len()
                )?;
                let mut details: Vec<_> = kind.details.iter().collect();
                details.sort_by_key(|(_, (count, _))| Reverse(*count));
                for (detail, (count, place)) in details.into_iter().take(EXAMPLES) {
                    writeln!(f, "    {count}x {detail}\n       {place}")?;
                }
            }
            if tally.kinds.is_empty() && tally.failed.is_empty() {
                writeln!(f, "  no differences")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::capture::{Event, Versions};
    use super::*;
    use serde_json::json;

    fn capture(redactor: u32, text: &str, command: &str) -> Capture {
        let effects = json!([{ "kind": "exec", "summary": command, "status": "confirmed" }]);
        let Value::Object(stored) = json!({ "provenance": "human", "effect_json": effects }) else {
            panic!("an object")
        };
        let event = Event {
            seq: 1,
            stored,
            words: 0,
            text: text.into(),
        };
        Capture {
            versions: Versions {
                schema: 1,
                parser: 1,
                redactor,
            },
            events: [(0, event)].into(),
            session: Map::new(),
            summary: json!({}),
            trail: json!({ "entries": effects }),
        }
    }

    #[test]
    fn a_report_shows_no_words_from_the_transcript() {
        let old = capture(
            1,
            "Ünïcode secret token=hunter2 for Alice",
            "deploy --key hunter2 zebra",
        );
        let new = capture(
            2,
            "Ünïcode secret token=[REDACTED] for Alice",
            "deploy --key [REDACTED] zebra",
        );

        let mut tally = Tally::default();
        tally.add(Harness::Claude, "session-1", Ok(compare(&old, &new)));
        let report = tally.to_string();

        assert!(report.contains("text redacted more: 1"));
        assert!(report.contains("aaaaa=[REDACTED] aaa Aaaaa"));
        for word in ["code", "secret", "token", "hunter2", "Alice", "deploy", "zebra"] {
            assert!(!report.contains(word), "{word} in {report}");
        }
    }

    #[test]
    fn a_stored_change_needs_a_new_version() {
        let old = capture(1, "token=hunter2", "ls");

        assert!(compare(&old, &capture(1, "token=[REDACTED]", "ls")).stale);
        assert!(compare(&old, &capture(1, "token=hunter2", "ls -l")).stale);
        assert!(!compare(&old, &capture(2, "token=[REDACTED]", "ls")).stale);
        assert!(!compare(&old, &capture(1, "token=hunter2", "ls")).stale);

        let mut new_schema = capture(1, "token=hunter2", "ls -l");
        new_schema.versions.schema = 2;
        assert!(!compare(&old, &new_schema).stale);
    }

    #[test]
    fn an_added_event_leaves_the_others_matched() {
        let old = capture(1, "same", "ls");
        let mut new = capture(2, "same", "ls");
        let event = new.events[&0].clone();
        new.events.insert(40, event);

        let kinds: Vec<String> = compare(&old, &new).changes.into_iter().map(|c| c.kind).collect();
        assert_eq!(kinds, ["event only in new"]);
    }
}
