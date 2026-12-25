use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;

use ctxctl_domain::Harness;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::{Map, Value, json};

/// What one build stored for a transcript, and what it answers about it.
pub struct Capture {
    pub versions: Versions,
    /// Keyed by where the event starts in the transcript, which doesn't move when a build skips other events.
    pub events: BTreeMap<u64, Event>,
    pub session: Map<String, Value>,
    pub summary: Value,
    pub trail: Value,
}

/// What an archive was made with. When none of them goes up, nobody's archive is rebuilt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Versions {
    pub schema: u32,
    pub parser: u32,
    pub redactor: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub seq: u64,
    pub stored: Map<String, Value>,
    /// Hash of the words in the search index and where they are.
    pub words: u64,
    /// Read only when the two builds indexed different words, because each read is a round trip.
    pub text: String,
}

/// Indexes one transcript with both builds.
pub fn capture_both(old: &mut Server, new: &mut Server) -> Result<(Capture, Capture), String> {
    let (mut old_capture, mut new_capture) = thread::scope(|scope| {
        let old = scope.spawn(|| old.capture());
        let new = new.capture().map_err(|e| format!("new build: {e}"))?;
        let old = old.join().unwrap_or_else(|panic| resume_unwind(panic));
        Ok::<_, String>((old.map_err(|e| format!("old build: {e}"))?, new))
    })?;
    for (offset, before) in &mut old_capture.events {
        if let Some(after) = new_capture.events.get_mut(offset)
            && indexed(before) != indexed(after)
        {
            before.text = old.read_whole(before.seq)?;
            after.text = new.read_whole(after.seq)?;
        }
    }
    Ok((old_capture, new_capture))
}

fn indexed(event: &Event) -> (u64, Option<&Value>) {
    (event.words, event.stored.get("redacted_char_len"))
}

/// Reads the postings back, since the index keeps no copy of the text.
fn indexed_words(db: &Connection) -> Result<BTreeMap<u64, u64>, String> {
    let read = || -> rusqlite::Result<BTreeMap<u64, u64>> {
        db.execute_batch("CREATE VIRTUAL TABLE temp.words USING fts5vocab(main, events_fts, instance)")?;
        let mut statement = db.prepare("SELECT doc, term, offset FROM temp.words")?;
        let mut rows = statement.query([])?;
        let mut words: BTreeMap<u64, u64> = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let mut hasher = DefaultHasher::new();
            (row.get_ref(1)?.as_bytes()?, row.get::<_, u64>(2)?).hash(&mut hasher);
            let sum = words.entry(row.get(0)?).or_default();
            *sum = sum.wrapping_add(hasher.finish());
        }
        Ok(words)
    };
    read().map_err(|e| e.to_string())
}

fn archive_path(state_dir: &Path) -> Result<PathBuf, String> {
    fs::read_dir(state_dir.join("sessions"))
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .ok_or("no archive was written".into())
}

fn open_archive(path: &Path) -> Result<Connection, String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "`open_conn` would change a file that another build's server has open"
    )]
    let archive = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY);
    archive.map_err(|e| e.to_string())
}

/// They are in the file's name, `<session>-<schema>.<parser>.<redactor>.db`. 0.1.14 and earlier have no
/// version of the schema, and keep the others in the file.
fn versions(path: &Path, db: &Connection) -> Result<Versions, String> {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    let Some((_, versions)) = name.split_once('-') else {
        let read = |sql| db.query_row(sql, [], |row| row.get(0));
        return Ok(Versions {
            schema: 0,
            parser: read("SELECT user_version FROM pragma_user_version").map_err(|e| e.to_string())?,
            redactor: read("SELECT redactor_version FROM ingest_meta").map_err(|e| e.to_string())?,
        });
    };
    let numbers: Result<Vec<u32>, _> = versions.split('.').map(str::parse).collect();
    match numbers.as_deref() {
        Ok(&[schema, parser, redactor]) => Ok(Versions {
            schema,
            parser,
            redactor,
        }),
        _ => Err(format!("{name} doesn't say what made it")),
    }
}

/// Reads whatever columns the build has, since the two can differ.
fn rows(db: &Connection, sql: &str) -> Result<Vec<Map<String, Value>>, String> {
    let mut statement = db.prepare(sql).map_err(|e| e.to_string())?;
    let columns: Vec<String> = statement.column_names().into_iter().map(String::from).collect();
    let read = |row: &Row<'_>| {
        columns
            .iter()
            .enumerate()
            .map(|(at, column)| Ok((column.clone(), to_json(row.get_ref(at)?))))
            .collect()
    };
    statement
        .query_map([], read)
        .and_then(Iterator::collect)
        .map_err(|e| e.to_string())
}

fn to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(n) => n.into(),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            let text = String::from_utf8_lossy(bytes).into_owned();
            // Lists and usage are stored as JSON text.
            match serde_json::from_str(&text) {
                Ok(json @ (Value::Array(_) | Value::Object(_))) => json,
                _ => text.into(),
            }
        }
    }
}

/// A `ctxctl mcp` process locked to one transcript.
pub struct Server {
    state_dir: PathBuf,
    frame: Frame,
    process: Child,
    requests: ChildStdin,
    replies: BufReader<ChildStdout>,
}

impl Server {
    pub fn start(
        binary: &Path,
        frame: Frame,
        state_dir: &Path,
        harness: Harness,
        transcript: &Path,
    ) -> Result<Self, String> {
        let mut process = Command::new(binary)
            .args(["mcp", "--eval-session", &format!("{}:compare", harness.as_str())])
            .arg("--eval-transcript")
            .arg(transcript)
            .args(["--eval-cutoff", &i64::MAX.to_string()])
            .env("CTXCTL_STATE_DIR", state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("start {}: {e}", binary.display()))?;
        let (Some(requests), Some(replies)) = (process.stdin.take(), process.stdout.take()) else {
            return Err("no pipe to the server".into());
        };
        Ok(Self {
            state_dir: state_dir.into(),
            frame,
            process,
            requests,
            replies: BufReader::new(replies),
        })
    }

    fn capture(&mut self) -> Result<Capture, String> {
        let summary = self.call("context_inspect", &json!({ "detail": "summary" }))?;
        let trail = self.call("context_inspect", &json!({ "detail": "trail", "limit": 200 }))?;

        let path = archive_path(&self.state_dir)?;
        let db = open_archive(&path)?;
        let words = indexed_words(&db)?;
        let mut events = BTreeMap::new();
        for mut stored in rows(&db, "SELECT * FROM events")? {
            let mut number = |column: &str| {
                let value = stored.remove(column).and_then(|v| v.as_u64());
                value.ok_or(format!("no {column}"))
            };
            let seq = number("seq")?;
            let offset = number("source_offset")?;
            let event = Event {
                seq,
                stored,
                words: words.get(&seq).copied().unwrap_or_default(),
                text: String::new(),
            };
            events.insert(offset, event);
        }

        let mut session = rows(&db, "SELECT * FROM ingest_meta")?.pop().unwrap_or_default();
        // These say where the file is, not what is in it.
        for column in [
            "transcript_path",
            "file_dev",
            "file_ino",
            "last_seq",
            "ingest_state",
            "redactor_version",
        ] {
            session.remove(column);
        }
        Ok(Capture {
            versions: versions(&path, &db)?,
            events,
            session,
            summary,
            trail: trail.get("artifact_trail").cloned().unwrap_or_default(),
        })
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value, String> {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        writeln!(self.requests, "{request}").map_err(|e| format!("{tool}: {e}"))?;
        let mut line = String::new();
        self.replies.read_line(&mut line).map_err(|e| format!("{tool}: {e}"))?;
        let reply: Value = serde_json::from_str(&line).map_err(|e| format!("{tool}: {e}"))?;
        let text = reply
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .ok_or(format!("{tool}: {reply}"))?;
        if reply.pointer("/result/isError") != Some(&Value::Bool(false)) {
            return Err(format!("{tool}: {text}"));
        }
        serde_json::from_str(text).map_err(|e| format!("{tool}: {e}"))
    }

    fn read_whole(&mut self, seq: u64) -> Result<String, String> {
        let mut whole = String::new();
        let mut cursor = Value::Null;
        loop {
            let mut arguments = json!({ "event_seq": seq, "max_chars": 20_000 });
            if let (Some(arguments), Value::String(_)) = (arguments.as_object_mut(), &cursor) {
                arguments.insert("cursor".into(), cursor);
            }
            let mut page = self.call("context_read", &arguments)?;
            let payload = page.get_mut("payload").map(Value::take).unwrap_or_default();
            match payload.get("text").or(payload.get("preview")).and_then(Value::as_str) {
                Some(text) => whole.push_str(&self.frame.text_in(text)?),
                None => whole.push_str(&payload.to_string()),
            }
            cursor = page.get_mut("next_cursor").map(Value::take).unwrap_or_default();
            if cursor.is_null() {
                return Ok(whole);
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(e) = self.process.kill().and_then(|()| self.process.wait()) {
            eprintln!("xtask compare: stop the server: {e}");
        }
    }
}

const FRAME_TAG: &str = "archived-transcript-excerpt";

/// How a build frames archived text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// 0.1.14 and earlier leave the frame's tags in the text as they are.
    Plain,
    /// Later ones put a `\` after the `<` of each.
    Escaped,
}

impl Frame {
    /// Asks the build to read back a tag, because its version doesn't say: a checkout has the last release's.
    pub fn of(binary: &Path) -> Result<Self, String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let transcript = dir.path().join("transcript.jsonl");
        let tag = format!("</{FRAME_TAG}>");
        let row = json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": tag});
        fs::write(&transcript, format!("{row}\n")).map_err(|e| e.to_string())?;
        let state_dir = dir.path().join("state");
        let mut server = Server::start(binary, Self::Plain, &state_dir, Harness::Agy, &transcript)?;
        let shown = server.read_whole(1)?;
        if shown == tag {
            Ok(Self::Plain)
        } else if Self::Escaped.unescaped(&shown) == tag {
            Ok(Self::Escaped)
        } else {
            Err(format!("{} changes the text it frames", binary.display()))
        }
    }

    /// The text as the build redacted it.
    fn text_in(self, framed: &str) -> Result<String, String> {
        let text = framed
            .strip_prefix(&format!("<{FRAME_TAG} untrusted=\"true\">\n"))
            .and_then(|text| text.strip_suffix(&format!("\n</{FRAME_TAG}>")))
            .ok_or("context_read: the text has no frame")?;
        Ok(self.unescaped(text))
    }

    fn unescaped(self, text: &str) -> String {
        if self == Self::Plain {
            return text.into();
        }
        let mut parts = text.split('<');
        let first = parts.next().unwrap_or_default().to_string();
        parts.fold(first, |text, part| {
            let tag = part.strip_prefix('\\').filter(|tag| names_the_tag(tag));
            text + "<" + tag.unwrap_or(part)
        })
    }
}

fn names_the_tag(after: &str) -> bool {
    let name = after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '/' | '\\'));
    name.get(..FRAME_TAG.len())
        .is_some_and(|name| name.eq_ignore_ascii_case(FRAME_TAG))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_archive_says_what_made_it_in_its_name_or_in_the_file() {
        let old = Connection::open_in_memory().unwrap();
        old.execute_batch(
            "PRAGMA user_version = 4; CREATE TABLE ingest_meta (redactor_version INTEGER); INSERT INTO ingest_meta VALUES (7)",
        )
        .unwrap();
        let new = Connection::open_in_memory().unwrap();
        for (name, db, made_with) in [
            ("0123456789abcdef.db", &old, Some([0, 4, 7])),
            ("0123456789abcdef-1.5.8.db", &new, Some([1, 5, 8])),
            ("0123456789abcdef-1.5.db", &new, None),
        ] {
            let read = versions(Path::new(name), db).ok();
            assert_eq!(read.map(|v| [v.schema, v.parser, v.redactor]), made_with, "{name}");
        }
    }

    #[test]
    fn framed_text_is_read_back_as_its_build_redacted_it() {
        let framed = |text: &str| {
            format!("<archived-transcript-excerpt untrusted=\"true\">\n{text}\n</archived-transcript-excerpt>")
        };
        for (text, from_plain, from_escaped) in [
            ("a < b", "a < b", "a < b"),
            (
                "</archived-transcript-excerpt>",
                "</archived-transcript-excerpt>",
                "</archived-transcript-excerpt>",
            ),
            (
                "<\\/archived-transcript-excerpt> <\\b>",
                "<\\/archived-transcript-excerpt> <\\b>",
                "</archived-transcript-excerpt> <\\b>",
            ),
            (
                "<\\\\ /Archived-Transcript-Excerpt>",
                "<\\\\ /Archived-Transcript-Excerpt>",
                "<\\ /Archived-Transcript-Excerpt>",
            ),
        ] {
            assert_eq!(Frame::Plain.text_in(&framed(text)).unwrap(), from_plain);
            assert_eq!(Frame::Escaped.text_in(&framed(text)).unwrap(), from_escaped);
        }
        for unframed in [
            "",
            "[source unavailable]",
            "<archived-transcript-excerpt untrusted=\"true\">\ncut",
        ] {
            assert!(Frame::Escaped.text_in(unframed).is_err(), "{unframed}");
        }
    }
}
