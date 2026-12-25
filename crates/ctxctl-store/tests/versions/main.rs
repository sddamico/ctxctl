//! An archive is rebuilt only when a version it was made with goes up. So the same input must give the
//! same result until that version does, and `tests/golden/` holds the results of the versions in use.
//!
//! This can't tell that a new input gives another result than it did before, because the code from before
//! isn't here. `xtask compare` runs every input recorded here through the last release too.

#![expect(
    clippy::panic,
    clippy::unwrap_used,
    reason = "a test fails with a panic, and so do its helpers"
)]

mod inputs;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs};

use ctxctl_domain::{Clock, Harness, REDACTOR_VERSION, Redactor, SessionKey};
use ctxctl_store::{ArchiveStore, SCHEMA_VERSION};
use ctxctl_transcript::{EventPayload, ParseOutcome, ToolOutcome, parse_line, parser_version};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use inputs::{shell_commands, texts_with_secrets};

const TESTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests");
const HARNESSES: [Harness; 3] = [Harness::Claude, Harness::Codex, Harness::Agy];
const UPDATE: &str = "UPDATE_GOLDEN=1 cargo test -p ctxctl-store --test versions";

/// A constant that forces a rebuild when it goes up, and its value.
type Versions = BTreeMap<String, u32>;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Golden<I> {
    versions: Versions,
    cases: Vec<Case<I>>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Case<I> {
    input: I,
    output: Value,
}

/// Runs every recorded input again, even one that has since left `inputs`, and refuses to record another
/// result for it until one of `versions` goes up.
fn check<I>(name: &str, versions: Versions, inputs: Vec<I>, run: impl Fn(&I) -> Value)
where
    I: Serialize + DeserializeOwned + PartialEq,
{
    let file = format!("golden/{name}.json");
    let path = Path::new(TESTS).join(&file);
    let recorded = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("tests/{file}: {e}. Restore it from git. Only a new harness starts with no versions and no cases")
    });
    let recorded: Golden<I> = serde_json::from_str(&recorded).unwrap();
    for (constant, before) in &recorded.versions {
        let now = versions.get(constant);
        assert!(
            now >= Some(before),
            "{constant} went down from {before} to {now:?} in tests/{file}"
        );
    }
    let changed = recorded.cases.iter().find(|case| run(&case.input) != case.output);
    if let Some(Case { input, output }) = changed
        && versions == recorded.versions
    {
        let constants = versions.keys().cloned().collect::<Vec<_>>().join(" or ");
        panic!(
            "{versions:?} are the same as before, but this input gives another result. Raise {constants}, then \
             run `{UPDATE}`.\ninput: {:#}\nwas: {output:#}\nnow: {:#}",
            json!(input),
            run(input)
        );
    }

    let cases = inputs.into_iter().map(|input| Case {
        output: run(&input),
        input,
    });
    let current = Golden {
        versions,
        cases: cases.collect(),
    };
    if current == recorded {
        return;
    }
    #[expect(clippy::disallowed_methods, reason = "it asks whoever runs the test, not the store")]
    let update = env::var_os("UPDATE_GOLDEN").is_some();
    assert!(update, "tests/{file} is out of date. Run `{UPDATE}`");
    fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&current).unwrap())).unwrap();
}

fn parser(harness: Harness) -> (String, u32) {
    (format!("parser_version({})", harness.as_str()), parser_version(harness))
}

fn schema_version() -> (String, u32) {
    ("SCHEMA_VERSION".to_string(), SCHEMA_VERSION)
}

fn redactor() -> (String, u32) {
    ("REDACTOR_VERSION".to_string(), REDACTOR_VERSION)
}

/// What an archive takes from a row. It names each field, so that moving one to another type changes nothing here.
fn describe(outcome: ParseOutcome) -> Value {
    let (event, facts) = match outcome {
        ParseOutcome::Event(event, facts) => (Some(event), facts),
        ParseOutcome::Facts(facts) => (None, facts),
        ParseOutcome::Bookkeeping => return Value::Null,
        ParseOutcome::Unrecognized { kind } => return json!({ "unrecognized": kind }),
    };
    // Whether each call failed, and `null` when the row doesn't say.
    let confirmations = facts.confirmations.iter().map(|call| {
        let failed = match call.outcome {
            ToolOutcome::Succeeded => Some(false),
            ToolOutcome::Failed => Some(true),
            ToolOutcome::Unknown => None,
        };
        json!([call.call_id, failed])
    });
    let mut taken = Map::new();
    taken.insert("confirmations".into(), confirmations.collect());
    taken.insert("model".into(), json!(facts.model));
    let usage = facts.usage;
    let usage = usage.map(|reply| json!({ "reply": reply.reply_id, "tokens": reply.usage }));
    taken.insert("usage".into(), json!(usage));
    taken.insert("context_window".into(), json!(facts.context_window));
    if let Some(event) = event {
        let payload = match event.payload {
            EventPayload::Text => json!({ "text": event.text }),
            EventPayload::Image { media_type } => json!({ "image": media_type }),
            EventPayload::Truncated { original_bytes } => {
                json!({ "truncated": event.text, "original_bytes": original_bytes })
            }
        };
        taken.insert("payload".into(), payload);
        taken.insert("provenance".into(), json!(event.provenance.as_str()));
        taken.insert("indexed".into(), json!(event.text));
        taken.insert("tool_name".into(), json!(event.tool_name));
        taken.insert("effects".into(), json!(event.tool_effects));
        taken.insert("is_compaction_boundary".into(), json!(event.is_compaction_boundary));
    }
    taken.into()
}

/// The harness's transcripts in `tests/fixtures/transcripts/`, whose names start with its own.
fn transcripts(harness: Harness) -> Vec<String> {
    let mut paths: Vec<PathBuf> = fs::read_dir(Path::new(TESTS).join("fixtures/transcripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    let is_from = |path: &Path, harness: Harness| {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        name.starts_with(&format!("{}_", harness.as_str()))
    };
    for path in &paths {
        assert!(
            HARNESSES.iter().any(|&harness| is_from(path, harness)),
            "{} doesn't start with a harness's name",
            path.display()
        );
    }
    paths.retain(|path| is_from(path, harness));
    paths.iter().map(|path| fs::read_to_string(path).unwrap()).collect()
}

/// A harness's record of a shell command.
fn shell_row(harness: Harness, command: &str) -> String {
    let row = match harness {
        Harness::Claude => json!({"type": "assistant", "cwd": "/home/me/repo", "message": {"content": [
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": command}}]}}),
        Harness::Codex => json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
            "type": "CommandExecution", "command": ["/bin/zsh", "-lc", command],
            "cwd": "file:///home/me/repo", "status": "completed"}}}),
        Harness::Agy => json!({"step_index": 4, "type": "PLANNER_RESPONSE", "tool_calls": [
            {"name": "run_command", "args": {"CommandLine": format!("cd /home/me/repo; {command}")}}]}),
    };
    row.to_string()
}

/// Rows that no parser takes anything from.
const UNREADABLE_ROWS: [&str; 4] = ["", "{", "[1]", "null"];

#[test]
fn a_parser_reads_a_row_the_same_way_until_its_version_goes_up() {
    for harness in HARNESSES {
        let transcripts = transcripts(harness);
        let rows = transcripts.iter().flat_map(|transcript| transcript.lines());
        let rows = rows.chain(UNREADABLE_ROWS).map(str::to_string);
        let commands = shell_commands().into_iter().map(|command| shell_row(harness, &command));
        check(
            harness.as_str(),
            Versions::from([parser(harness)]),
            rows.chain(commands).collect(),
            |row: &String| match parse_line(harness, row) {
                Ok(outcome) => describe(outcome),
                Err(e) => json!({ "error": e.to_string() }),
            },
        );
    }
}

#[test]
fn a_text_is_redacted_the_same_way_until_the_version_goes_up() {
    check(
        "redactor",
        Versions::from([redactor()]),
        texts_with_secrets(),
        |text: &String| json!(Redactor.redact(text).as_str()),
    );
}

/// Raising any of the versions rebuilds the archive, so any may explain a change.
#[test]
fn a_session_is_archived_the_same_way_until_a_version_goes_up() {
    for harness in HARNESSES {
        let mut sessions = transcripts(harness);
        // A row that the harness is still writing has no newline.
        sessions.push(format!("{}\n{{\"type\":", UNREADABLE_ROWS.join("\n")));
        let rows = |session: String| session.split_inclusive('\n').map(str::to_string).collect();
        check(
            &format!("{}_archive", harness.as_str()),
            Versions::from([schema_version(), parser(harness), redactor()]),
            sessions.into_iter().map(rows).collect(),
            |rows: &Vec<String>| archived(harness, rows),
        );
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now_unix_secs(&self) -> u64 {
        1_700_000_000
    }
}

/// All that an archive holds once it has ingested a transcript of these rows.
fn archived(harness: Harness, rows: &[String]) -> Value {
    // JSON can't record a byte that isn't UTF-8, so this character stands for one.
    let transcript = rows.concat();
    let transcript: Vec<&[u8]> = transcript.split('\u{FFFD}').map(str::as_bytes).collect();
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("transcript.jsonl");
    fs::write(&path, transcript.join(&0xFF)).unwrap();
    let id = "session".to_string();
    let key = match harness {
        Harness::Claude => SessionKey::Claude {
            session_id: id,
            agent_id: None,
        },
        Harness::Codex => SessionKey::Codex { thread_id: id },
        Harness::Agy => SessionKey::Agy { conversation_id: id },
    };
    let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
    store.ingest_session(&key, &path, &FixedClock).unwrap();
    let file = fs::read_dir(tmp.path().join("state/sessions")).unwrap().next();
    #[expect(
        clippy::disallowed_methods,
        reason = "it reads the file itself, not what the store makes of it"
    )]
    let archive = Connection::open(file.unwrap().unwrap().path()).unwrap();

    let mut session = select(&archive, "SELECT * FROM ingest_meta");
    for row in &mut session {
        // These say where the transcript is.
        for column in ["transcript_path", "file_dev", "file_ino"] {
            assert!(row.remove(column).is_some(), "ingest_meta has no {column}");
        }
    }
    json!({
        // An archive made with another schema breaks unless it is replaced.
        "schema": schema(&archive),
        "session": session,
        "events": select(&archive, "SELECT * FROM events ORDER BY seq"),
        "tool_calls": select(&archive, "SELECT * FROM tool_calls"),
        "model_changes": select(&archive, "SELECT * FROM model_changes"),
        "replies": select(&archive, "SELECT * FROM replies"),
        "skipped_rows": select(&archive, "SELECT * FROM skipped_rows"),
        "words": indexed(&archive, "events_fts", |words| words.join(" ")),
        // Each starts one character after the one before it.
        "trigrams": indexed(&archive, "events_trigram", |trigrams| {
            let starts = trigrams.iter().filter_map(|trigram| trigram.chars().next());
            starts.chain(trigrams.last().into_iter().flat_map(|last| last.chars().skip(1))).collect()
        }),
    })
}

/// Every statement that made the archive, but not those of the tables that FTS5 makes for itself.
fn schema(archive: &Connection) -> Vec<String> {
    let mut statement = archive
        .prepare(
            "SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL
             AND name NOT IN (SELECT name FROM pragma_table_list WHERE type = 'shadow') ORDER BY name",
        )
        .unwrap();
    let statements = statement.query_map([], |row| row.get::<_, String>(0)).unwrap();
    statements
        .map(|sql| sql.unwrap().split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// The rows, with whatever columns they have.
fn select(archive: &Connection, sql: &str) -> Vec<Map<String, Value>> {
    let mut statement = archive.prepare(sql).unwrap();
    let columns: Vec<String> = statement.column_names().into_iter().map(String::from).collect();
    let rows = statement.query_map([], |row| {
        let value = |(at, column): (usize, &String)| Ok((column.clone(), to_json(row.get_ref(at)?)));
        columns.iter().enumerate().map(value).collect()
    });
    rows.unwrap().map(Result::unwrap).collect()
}

fn to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(n) => n.into(),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            let text = str::from_utf8(bytes).unwrap();
            // Lists and usage are stored as JSON text.
            match serde_json::from_str(text) {
                Ok(json @ (Value::Array(_) | Value::Object(_))) => json,
                _ => text.into(),
            }
        }
    }
}

/// The terms that a search index holds for each event, in order and put together by `join`. The index keeps
/// no copy of the text.
fn indexed(archive: &Connection, index: &str, join: impl Fn(&[String]) -> String) -> BTreeMap<u64, String> {
    archive
        .execute_batch(&format!(
            "CREATE VIRTUAL TABLE temp.{index}_terms USING fts5vocab(main, {index}, instance)"
        ))
        .unwrap();
    let mut statement = archive
        .prepare(&format!(
            "SELECT doc, term FROM temp.{index}_terms ORDER BY doc, offset"
        ))
        .unwrap();
    let terms = statement
        .query_map([], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?)))
        .unwrap();
    let mut documents: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    for (document, term) in terms.map(Result::unwrap) {
        documents.entry(document).or_default().push(term);
    }
    let joined = documents.into_iter().map(|(document, terms)| (document, join(&terms)));
    joined.collect()
}
