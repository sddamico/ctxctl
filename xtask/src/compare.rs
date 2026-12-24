//! Indexes the local transcripts, and the inputs that `tests/golden/` records, with two ctxctl builds and
//! reports what differs.

mod capture;
mod diff;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use ctxctl_app::AppConfig;
use ctxctl_domain::Harness;
use serde_json::{Value, json};

use capture::{Server, capture_both};
use diff::{Tally, compare};

struct Transcript {
    harness: Harness,
    path: PathBuf,
    /// Enough to find the file without printing the project it belongs to.
    label: String,
}

pub fn run(root: &Path, old: &Path, new: Option<PathBuf>) -> Result<(), String> {
    let new = match new {
        Some(path) => path,
        None => build(root)?,
    };
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut transcripts = recorded_inputs(root, dir.path())?;
    transcripts.extend(local_transcripts(&AppConfig::from_env()));
    let next = AtomicUsize::new(0);
    let tally = Mutex::new(Tally::default());

    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().map_or(1, usize::from) {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(transcript) = transcripts.get(at) else { break };
                    if at.is_multiple_of(100) {
                        eprintln!("{at} of {} transcripts", transcripts.len());
                    }
                    let found = compare_builds(transcript, old, &new);
                    if let Ok(mut tally) = tally.lock() {
                        tally.add(transcript.harness, &transcript.label, found);
                    }
                }
            });
        }
    });

    let tally = tally.into_inner().map_err(|e| e.to_string())?;
    println!("{tally}");
    tally.verdict()
}

fn build(root: &Path) -> Result<PathBuf, String> {
    let status = Command::new(env!("CARGO"))
        .args(["build", "--release", "-p", "ctxctl"])
        .current_dir(root)
        .status()
        .map_err(|e| format!("cargo build: {e}"))?;
    if !status.success() {
        return Err("cargo build failed".into());
    }
    Ok(root.join("target/release/ctxctl"))
}

fn compare_builds(transcript: &Transcript, old: &Path, new: &Path) -> Result<diff::Comparison, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    // A live session keeps writing, so both builds read the same copy.
    let copy = dir.path().join("transcript.jsonl");
    fs::copy(&transcript.path, &copy).map_err(|e| e.to_string())?;
    let start = |binary, state_dir| Server::start(binary, &dir.path().join(state_dir), transcript.harness, &copy);
    let (old, new) = capture_both(&mut start(old, "old")?, &mut start(new, "new")?)?;
    Ok(compare(&old, &new))
}

/// The inputs in `tests/golden/`, as a transcript for each file. A new one can be recorded there with a
/// result that no release gives, because `cargo test` has no other build to ask.
fn recorded_inputs(root: &Path, dir: &Path) -> Result<Vec<Transcript>, String> {
    let write = |harness: Harness, name: &str, row: fn(&str) -> String| {
        let file = format!("tests/golden/{name}.json");
        let golden = fs::read_to_string(root.join(&file)).map_err(|e| format!("{file}: {e}"))?;
        let golden: Value = serde_json::from_str(&golden).map_err(|e| format!("{file}: {e}"))?;
        let cases = golden.get("cases").and_then(Value::as_array);
        let rows: Option<String> = cases
            .ok_or(format!("{file} has no cases"))?
            .iter()
            .map(|case| Some(row(case.get("input")?.as_str()?) + "\n"))
            .collect();
        let path = dir.join(format!("{name}.jsonl"));
        fs::write(&path, rows.ok_or(format!("{file} has a case without an input"))?).map_err(|e| e.to_string())?;
        Ok::<_, String>(Transcript {
            harness,
            path,
            label: file,
        })
    };
    let prompt = |text: &str| json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text}).to_string();
    Ok(vec![
        write(Harness::Claude, "claude", str::to_string)?,
        write(Harness::Codex, "codex", str::to_string)?,
        write(Harness::Agy, "agy", str::to_string)?,
        // Any harness will do: each redacts what it indexes.
        write(Harness::Agy, "redactor", prompt)?,
    ])
}

fn local_transcripts(config: &AppConfig) -> Vec<Transcript> {
    let mut found = Vec::new();
    for (harness, root) in [
        (Harness::Claude, config.claude_config_dir.join("projects")),
        (Harness::Codex, config.codex_home.join("sessions")),
        (Harness::Agy, config.agy_data_dir.join("brain")),
    ] {
        let mut dirs = vec![root];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    dirs.push(path);
                } else if is_transcript(harness, &path) {
                    let label = local_label(harness, &path);
                    found.push(Transcript { harness, path, label });
                }
            }
        }
    }
    // The longest take minutes, so start them first.
    found.sort_by_cached_key(|t| std::cmp::Reverse(fs::metadata(&t.path).map_or(0, |meta| meta.len())));
    found
}

fn local_label(harness: Harness, path: &Path) -> String {
    let name = match harness {
        Harness::Claude | Harness::Codex => path.file_stem(),
        Harness::Agy => path.ancestors().nth(3).and_then(Path::file_name),
    };
    name.unwrap_or_default().to_string_lossy().into_owned()
}

fn is_transcript(harness: Harness, path: &Path) -> bool {
    match harness {
        Harness::Claude | Harness::Codex => path.extension().is_some_and(|ext| ext == "jsonl"),
        Harness::Agy => path.file_name().is_some_and(|name| name == "transcript_full.jsonl"),
    }
}
