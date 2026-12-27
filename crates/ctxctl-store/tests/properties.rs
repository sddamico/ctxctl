#![expect(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[path = "../../../tests/support/planted_secret.rs"]
mod planted_secret;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use ctxctl_domain::{
    Clock, EventSeq, Harness, PolicyLimits, ReadCursor, ReadCutoff, ReadPayload, SearchMode, SearchQuery, SessionKey,
};
use ctxctl_store::{ArchiveStore, EventOrder, SessionArchive};
use planted_secret::{PlantedSecret, planted_secret};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::property_test;
use proptest::sample::{Index, select};
use serde_json::json;
use tempfile::TempDir;

struct FixedClock;

impl Clock for FixedClock {
    fn now_unix_secs(&self) -> u64 {
        1_700_000_000
    }
}

struct Archive {
    dir: TempDir,
    store: ArchiveStore,
    key: SessionKey,
}

impl Archive {
    fn new(harness: Harness) -> Self {
        let dir = TempDir::new().unwrap();
        let id = "session".to_string();
        Self {
            store: ArchiveStore::open(dir.path().join("state")).unwrap(),
            key: match harness {
                Harness::Claude => SessionKey::Claude {
                    session_id: id,
                    agent_id: None,
                },
                Harness::Codex => SessionKey::Codex { thread_id: id },
                Harness::Agy => SessionKey::Agy { conversation_id: id },
            },
            dir,
        }
    }

    fn transcript(&self) -> PathBuf {
        self.dir.path().join("transcript.jsonl")
    }

    fn append_and_ingest(&self, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.transcript())
            .unwrap();
        file.write_all(bytes).unwrap();
        self.store
            .ingest_session(&self.key, &self.transcript(), &FixedClock)
            .unwrap();
    }

    fn search(&self, query: &str, mode: SearchMode) -> String {
        let query = SearchQuery {
            query: query.to_string(),
            mode,
            provenance: None,
            limit: 50,
        };
        let results = self.at(ReadCutoff::Live).search(&query, PolicyLimits::default());
        format!("{:?}", results.unwrap().hits)
    }

    fn at(&self, cutoff: ReadCutoff) -> SessionArchive {
        self.store.archive_at(&self.key, cutoff).unwrap().unwrap()
    }

    fn contents(&self) -> String {
        self.contents_at(ReadCutoff::Live)
    }

    /// Everything the archive tells an agent about the session.
    fn contents_at(&self, cutoff: ReadCutoff) -> String {
        let mut out = String::new();
        let archive = self.at(cutoff);
        for order in [EventOrder::Oldest, EventOrder::Heaviest] {
            writeln!(out, "{:?}", archive.list_events(order, 200, usize::MAX).unwrap()).unwrap();
        }
        writeln!(out, "{:?}", archive.event_counts().unwrap()).unwrap();
        writeln!(out, "{:?}", archive.artifact_trail().unwrap()).unwrap();
        writeln!(out, "{:?}", archive.recorded_usage().unwrap()).unwrap();
        writeln!(out, "{:?}", archive.skipped_rows().unwrap()).unwrap();
        writeln!(out, "{:?}", archive.load_human_quotes().unwrap()).unwrap();
        for event in archive.load_redacted_events().unwrap() {
            let page = archive.read_event(event.seq, None, usize::MAX);
            writeln!(out, "{event:?} {:?}", page.unwrap()).unwrap();
        }
        out
    }
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
    entries
        .flat_map(|path| if path.is_dir() { files_in(&path) } else { vec![path] })
        .collect()
}

/// A transcript that carries `text` in each place a harness records text.
fn transcript_with(harness: Harness, text: &str) -> String {
    let rows = match harness {
        Harness::Claude => {
            let tool = |id: &str, name: &str, input| {
                json!({"type": "assistant", "message": {"role": "assistant", "id": id, "model": "claude-opus-5-5",
                    "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}})
            };
            vec![
                json!({"type": "user", "origin": {"kind": "human"}, "message": {"role": "user", "content": text}}),
                json!({"type": "assistant", "message": {"role": "assistant", "id": "m1", "model": "claude-opus-5-5",
                    "content": [{"type": "text", "text": text}]}}),
                tool("t1", "Bash", json!({"command": text})),
                tool("t2", "Write", json!({"file_path": "/repo/.env", "content": text})),
                json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": text}]}}),
                json!({"type": "user", "isCompactSummary": true, "message": {"role": "user", "content": text}}),
            ]
        }
        Harness::Codex => vec![
            json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": text}]}}),
            json!({"type": "response_item", "payload": {"type": "agent_message", "author": "/root/a", "recipient": "/root",
                "content": [{"type": "input_text", "text": text}]}}),
            json!({"type": "response_item", "payload": {"type": "function_call", "name": "shell", "call_id": "c1",
                "arguments": json!({"command": text}).to_string()}}),
            json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1",
                "output": text}}),
            json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "CommandExecution",
                "command": ["/bin/sh", "-lc", text], "cwd": "file:///repo", "status": "completed"}}}),
            json!({"type": "compacted", "payload": {"message": text}}),
        ],
        Harness::Agy => vec![
            json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text}),
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "content": text, "tool_calls": [
                {"name": "run_command", "args": {"CommandLine": text}},
                {"name": "write_to_file", "args": {"TargetFile": "/repo/.env", "CodeContent": text}}]}),
            json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": text}),
        ],
    };
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn harness() -> impl Strategy<Value = Harness> {
    select(vec![Harness::Claude, Harness::Codex, Harness::Agy])
}

#[property_test(config = ProptestConfig { cases: 128, ..ProptestConfig::default() })]
fn a_secret_in_a_session_never_reaches_the_archive_or_the_agent(
    #[strategy = harness()] harness: Harness,
    #[strategy = planted_secret()] planted: PlantedSecret,
) {
    let archive = Archive::new(harness);
    archive.append_and_ingest(transcript_with(harness, &planted.text).as_bytes());

    let contents = archive.contents();
    prop_assert_eq!(planted.leaked_piece(&contents), None, "in {}", contents);
    for file in files_in(&archive.dir.path().join("state")) {
        let bytes = fs::read(&file).unwrap();
        prop_assert_eq!(
            planted.leaked_piece(&String::from_utf8_lossy(&bytes)),
            None,
            "in {:?}",
            file
        );
    }
    for piece in planted.pieces().take(3) {
        prop_assert_eq!(archive.search(piece, SearchMode::Literal), "[]");
        prop_assert_eq!(archive.search(piece, SearchMode::Fts), "[]");
    }
}

/// Rows from a real session's fixture, in any order and number.
fn session_rows() -> impl Strategy<Value = (Harness, String)> {
    let fixture = select(vec![
        (
            Harness::Claude,
            include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl"),
        ),
        (
            Harness::Claude,
            include_str!("../../../tests/fixtures/transcripts/claude_repl.jsonl"),
        ),
        (
            Harness::Codex,
            include_str!("../../../tests/fixtures/transcripts/codex_sample.jsonl"),
        ),
        (
            Harness::Codex,
            include_str!("../../../tests/fixtures/transcripts/codex_script_tools.jsonl"),
        ),
        (
            Harness::Agy,
            include_str!("../../../tests/fixtures/transcripts/agy_sample.jsonl"),
        ),
        (
            Harness::Claude,
            include_str!("../../../tests/fixtures/transcripts/claude_every_row.jsonl"),
        ),
        (
            Harness::Codex,
            include_str!("../../../tests/fixtures/transcripts/codex_every_row.jsonl"),
        ),
        (
            Harness::Agy,
            include_str!("../../../tests/fixtures/transcripts/agy_every_row.jsonl"),
        ),
    ]);
    fixture.prop_flat_map(|(harness, rows)| {
        let rows: Vec<&str> = rows.lines().collect();
        vec(select(rows), 1..20).prop_map(move |rows| (harness, rows.join("\n") + "\n"))
    })
}

#[property_test(config = ProptestConfig { cases: 128, ..ProptestConfig::default() })]
fn a_session_read_as_it_grows_matches_one_read_at_the_end(
    #[strategy = session_rows()] session: (Harness, String),
    #[strategy = vec(any::<Index>(), 0..6)] pauses: Vec<Index>,
) {
    let (harness, rows) = session;
    let mut pauses: Vec<usize> = pauses.iter().map(|at| at.index(rows.len())).collect();
    pauses.sort_unstable();

    let whole = Archive::new(harness);
    whole.append_and_ingest(rows.as_bytes());

    let growing = Archive::new(harness);
    let mut written = 0;
    for pause in pauses.into_iter().chain([rows.len()]) {
        growing.append_and_ingest(&rows.as_bytes()[written..pause]);
        written = pause;
    }
    prop_assert_eq!(growing.contents(), whole.contents());
}

/// The rows after an event that hold no event of their own belong to it, so the session as it was at an
/// event is the one that ended just before the next.
#[property_test(config = ProptestConfig { cases: 48, ..ProptestConfig::default() })]
fn a_cutoff_shows_a_session_as_it_was_at_that_event(#[strategy = session_rows()] session: (Harness, String)) {
    let (harness, rows) = session;
    let archive = Archive::new(harness);
    let mut as_it_was = BTreeMap::new();
    for row in rows.split_inclusive('\n') {
        archive.append_and_ingest(row.as_bytes());
        let counts = archive.at(ReadCutoff::Live).event_counts().unwrap();
        as_it_was.insert(counts.indexed_through, archive.contents());
    }
    for (last_event, contents) in as_it_was {
        let cutoff = ReadCutoff::At(last_event.unwrap_or(EventSeq(0)));
        prop_assert_eq!(archive.contents_at(cutoff), contents, "at {:?}", cutoff);
    }
}

/// So few letters give many events that have a query's trigrams and not the query.
#[property_test(config = ProptestConfig { cases: 128, ..ProptestConfig::default() })]
fn a_literal_search_finds_the_events_that_hold_its_text(
    #[strategy = vec("[abBé \"]{0,12}", 1..12)] texts: Vec<String>,
    #[strategy = "[abBé \"]{3,5}"] text: String,
) {
    let archive = Archive::new(Harness::Agy);
    let mut holding = Vec::new();
    for (seq, said) in (1..).zip(&texts) {
        let said = format!(".{said}.");
        let row = json!({"step_index": seq, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": said});
        archive.append_and_ingest(format!("{row}\n").as_bytes());
        if said.to_ascii_lowercase().contains(&text.to_ascii_lowercase()) {
            holding.insert(0, EventSeq(seq));
        }
    }
    let archive = archive.at(ReadCutoff::Live);
    for limit in [1, texts.len()] {
        let query = SearchQuery {
            query: text.clone(),
            mode: SearchMode::Literal,
            provenance: None,
            limit,
        };
        let found = archive.search(&query, PolicyLimits::default()).unwrap().hits;
        let found: Vec<EventSeq> = found.iter().map(|hit| hit.event_seq).collect();
        prop_assert_eq!(&found, &holding[..limit.min(holding.len())]);
    }
}

#[property_test(config = ProptestConfig { cases: 128, ..ProptestConfig::default() })]
fn the_pages_of_a_read_join_up_to_the_whole_event(
    #[strategy = "\\PC{1,200}"] text: String,
    #[strategy = 1..40_usize] page_chars: usize,
) {
    prop_assume!(!text.trim().is_empty());
    let archive = Archive::new(Harness::Agy);
    let row = json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text});
    archive.append_and_ingest(format!("{row}\n").as_bytes());
    let archive = archive.at(ReadCutoff::Live);
    let events = archive.load_redacted_events().unwrap();

    let mut joined = String::new();
    let mut cursor = None;
    loop {
        let read = archive.read_event(events[0].seq, cursor.as_deref(), page_chars);
        let page = read.unwrap();
        let ReadPayload::Text { text } = page.payload else {
            panic!("expected text");
        };
        prop_assert!(text.char_len() <= page_chars);
        joined.push_str(text.as_str());
        cursor = page.next_cursor.map(ReadCursor::encode);
        if cursor.is_none() {
            break;
        }
    }
    prop_assert_eq!(joined, events[0].text.as_str());
}
