#![expect(clippy::unwrap_used, reason = "a panic is how a test fails")]

#[path = "../../../tests/support/planted_secret.rs"]
mod planted_secret;

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use ctxctl_domain::{
    Clock, Harness, PolicyLimits, ReadCursor, ReadCutoff, ReadPayload, SearchMode, SearchQuery, SessionKey,
};
use ctxctl_store::{ArchiveStore, EventOrder};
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
            cutoff: ReadCutoff::Live,
        };
        format!(
            "{:?}",
            self.store
                .search(&self.key, &query, PolicyLimits::default())
                .unwrap()
                .hits
        )
    }

    /// Everything the archive tells an agent about the session.
    fn contents(&self) -> String {
        let mut out = String::new();
        let live = ReadCutoff::Live;
        for order in [EventOrder::Oldest, EventOrder::Heaviest] {
            let events = self.store.list_events(&self.key, order, 200, usize::MAX, live);
            writeln!(out, "{:?}", events.unwrap()).unwrap();
        }
        writeln!(out, "{:?}", self.store.event_counts(&self.key, live).unwrap()).unwrap();
        writeln!(out, "{:?}", self.store.artifact_trail(&self.key, live).unwrap()).unwrap();
        writeln!(out, "{:?}", self.store.recorded_usage(&self.key, live).unwrap()).unwrap();
        writeln!(
            out,
            "{:?}",
            self.store.load_human_quotes(&self.key, ReadCutoff::Live).unwrap()
        )
        .unwrap();
        for event in self.store.load_redacted_events(&self.key, ReadCutoff::Live).unwrap() {
            let page = self
                .store
                .read_event(&self.key, event.seq, None, usize::MAX, ReadCutoff::Live);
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

#[property_test(config = ProptestConfig { cases: 128, ..ProptestConfig::default() })]
fn the_pages_of_a_read_join_up_to_the_whole_event(
    #[strategy = "\\PC{1,200}"] text: String,
    #[strategy = 1..40_usize] page_chars: usize,
) {
    prop_assume!(!text.trim().is_empty());
    let archive = Archive::new(Harness::Agy);
    let row = json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text});
    archive.append_and_ingest(format!("{row}\n").as_bytes());
    let events = archive
        .store
        .load_redacted_events(&archive.key, ReadCutoff::Live)
        .unwrap();

    let mut joined = String::new();
    let mut cursor = None;
    loop {
        let read = archive.store.read_event(
            &archive.key,
            events[0].seq,
            cursor.as_deref(),
            page_chars,
            ReadCutoff::Live,
        );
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
