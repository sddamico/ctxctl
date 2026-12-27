//! Runs `ctxctl` the way a harness does, and checks its exit code, answer and stderr.

#![expect(clippy::unwrap_used, reason = "a panic is how a test fails")]
#![expect(clippy::disallowed_methods, reason = "the tests write files and run the binary")]

#[path = "../../../tests/support/binary.rs"]
mod binary;

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

const CLAUDE: [&str; 2] = ["claude", "post-tool-batch"];
const CODEX: [&str; 2] = ["codex", "user-prompt-submit"];
const AGY: [&str; 2] = ["agy", "pre-invocation"];

fn ctxctl(state_dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    ctxctl_with(&[], state_dir, args, stdin)
}

fn ctxctl_with(env: &[(&str, &OsStr)], state_dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(binary::ctxctl())
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .env("HOME", state_dir)
        .env("CTXCTL_STATE_DIR", state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(err) = child.stdin.take().unwrap().write_all(stdin) {
        // A command that has no use for its input can exit before it is written.
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}

/// What the hook printed on stderr, once it has let the harness carry on.
fn complaint(state_dir: &Path, hook: [&str; 2], stdin: &[u8]) -> String {
    let out = ctxctl(state_dir, &["hook", hook[0], hook[1]], stdin);
    assert!(out.status.success(), "{hook:?}: {}", out.status);
    // Claude Code would put it into the prompt for the summary.
    let answer = if hook == ["claude", "pre-compact"] { "" } else { "{}\n" };
    assert_eq!(String::from_utf8(out.stdout).unwrap(), answer, "{hook:?}");
    String::from_utf8(out.stderr).unwrap()
}

#[test]
fn a_hook_reports_input_it_cannot_use_and_lets_the_harness_carry_on() {
    let tmp = TempDir::new().unwrap();
    for hook in [CLAUDE, CODEX, AGY] {
        for stdin in [&b""[..], b"{\"session_id\": ", b"\xff"] {
            let stderr = complaint(tmp.path(), hook, stdin);
            assert!(
                stderr.starts_with("ctxctl: could not read the hook's input: "),
                "{hook:?}: {stderr}"
            );
            assert_eq!(stderr.lines().count(), 1, "{hook:?}: {stderr}");
        }
    }
    for (hook, input, field) in [
        (CLAUDE, json!({"session_id": "s1"}), "transcript_path"),
        (CLAUDE, json!({"transcript_path": "/none/s1.jsonl"}), "session_id"),
        (
            ["claude", "pre-tool-use"],
            json!({"session_id": "s1", "transcript_path": "/none/s1.jsonl"}),
            "tool_use_id",
        ),
        (CODEX, json!({"session_id": "t1"}), "transcript_path"),
        (AGY, json!({"conversationId": "c1"}), "invocationNum"),
        (AGY, json!({"invocationNum": 0}), "conversationId"),
        (
            AGY,
            json!({"invocationNum": 0, "conversationId": "c1"}),
            "artifactDirectoryPath",
        ),
    ] {
        let stderr = complaint(tmp.path(), hook, input.to_string().as_bytes());
        let expected = format!("ctxctl: could not read the hook's input: missing field `{field}`");
        assert!(stderr.starts_with(&expected), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
    }
}

/// Claude Code waits for the server when a session starts, so indexing waits for the first tool call.
#[test]
fn an_mcp_server_indexes_nothing_until_a_tool_is_called() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("s1.jsonl");
    fs::write(
        &transcript,
        include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl"),
    )
    .unwrap();
    let bind = json!({"session_id": "s1", "transcript_path": transcript, "tool_use_id": "toolu_1"});
    complaint(tmp.path(), ["claude", "pre-tool-use"], bind.to_string().as_bytes());

    let start = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "context_inspect", "arguments": {}, "_meta": {"claudecode/toolUseId": "toolu_1"}}});
    for (requests, archives) in [
        (format!("{start}\n{list}\n"), 0),
        (format!("{start}\n{list}\n{call}\n"), 1),
    ] {
        let out = ctxctl(tmp.path(), &["mcp"], requests.as_bytes());
        assert_eq!(out.stdout.lines().count(), requests.lines().count());
        let indexed = fs::read_dir(tmp.path().join("sessions")).unwrap();
        let is_archive = |name: &OsStr| name.to_string_lossy().ends_with(".db");
        assert_eq!(
            indexed
                .filter(|file| is_archive(&file.as_ref().unwrap().file_name()))
                .count(),
            archives
        );
    }
}

/// The result of one tool call to a server started with `flags`.
fn tool_result(state_dir: &Path, flags: &[&str], params: &Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
    let args = [&["mcp"], flags].concat();
    let out = ctxctl(state_dir, &args, format!("{call}\n").as_bytes());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    reply.get("result").cloned().unwrap()
}

#[test]
fn a_call_that_no_harness_identifies_is_refused_without_blaming_one() {
    let tmp = TempDir::new().unwrap();
    for meta in [
        json!(null),
        json!({}),
        json!({"sessionId": "s1"}),
        json!({"threadId": ""}),
    ] {
        let result = tool_result(
            tmp.path(),
            &[],
            &json!({"name": "context_inspect", "arguments": {}, "_meta": meta}),
        );
        assert_eq!(result["isError"], true, "{meta}");
        assert_eq!(
            result["content"][0]["text"], "session binding failed: missing session binding metadata",
            "{meta}"
        );
    }
}

/// `xtask compare` passes these flags to released binaries, so their names and meaning can't change.
#[test]
fn a_server_can_be_pinned_to_one_session_up_to_a_cutoff() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("t.jsonl");
    let prompts = ["the port is 5150", "the port is 48213"]
        .map(|text| json!({"type": "user", "message": {"role": "user", "content": text}}).to_string() + "\n");
    fs::write(&transcript, prompts.concat()).unwrap();
    let search = json!({"name": "context_search", "arguments": {"query": "the port is", "mode": "literal"}});
    let pin = [
        "--eval-session",
        "claude:s1",
        "--eval-transcript",
        transcript.to_str().unwrap(),
    ];

    for (cutoff, hits) in [(&["--eval-cutoff", "1"][..], 1), (&["--eval-cutoff", "2"], 2), (&[], 2)] {
        let result = tool_result(tmp.path(), &[&pin, cutoff].concat(), &search);
        let found: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(found["hits"].as_array().unwrap().len(), hits, "{cutoff:?}");
    }
    for half in [
        &pin[..2],
        &pin[2..],
        &["--eval-cutoff", "1"],
        &["--eval-session", "nonsense"],
    ] {
        assert!(
            !ctxctl(tmp.path(), &[&["mcp"], half].concat(), b"").status.success(),
            "{half:?}"
        );
    }
    let help = ctxctl(tmp.path(), &["mcp", "--help"], b"").stdout;
    assert!(!String::from_utf8(help).unwrap().contains("--eval"));
}

/// A server pinned to a transcript with these rows, and the text it answers a tool call with.
fn pinned_call(state_dir: &Path, transcript: &Path, params: &Value) -> (bool, String) {
    let pin = [
        "--eval-session",
        "claude:s1",
        "--eval-transcript",
        transcript.to_str().unwrap(),
    ];
    let result = tool_result(state_dir, &pin, params);
    let text = result.pointer("/content/0/text").and_then(Value::as_str).unwrap();
    (result.get("isError") == Some(&json!(true)), text.to_string())
}

#[test]
fn a_search_leaves_out_an_event_it_cannot_read_back_and_says_so() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("t.jsonl");
    // Ingest checks only the start and the end of what it has indexed, so the change must be between them.
    let prompts = ["first", "second", "third"].map(|word| {
        let text = format!("the port is {word} {}", "x".repeat(600));
        json!({"type": "user", "message": {"role": "user", "content": text}}).to_string() + "\n"
    });
    fs::write(&transcript, prompts.concat()).unwrap();
    let search = json!({"name": "context_search", "arguments": {"query": "the port is", "mode": "literal"}});
    let found = || {
        let (is_error, text) = pinned_call(tmp.path(), &transcript, &search);
        assert!(!is_error, "{text}");
        let answer: Value = serde_json::from_str(&text).unwrap();
        let seqs: Vec<u64> = answer["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["event_seq"].as_u64().unwrap())
            .collect();
        (seqs, answer.get("unreadable_events").cloned())
    };
    assert_eq!(found(), (vec![3, 2, 1], None));

    let [first, second, third] = &prompts;
    let damaged = "#".repeat(second.len() - 1);
    fs::write(&transcript, format!("{first}{damaged}\n{third}")).unwrap();
    assert_eq!(found(), (vec![3, 1], Some(json!(1))));

    let read = json!({"name": "context_read", "arguments": {"event_seq": 2}});
    assert_eq!(
        pinned_call(tmp.path(), &transcript, &read),
        (
            true,
            "event 2 can't be read back: the transcript changed after it was indexed".into()
        )
    );
}

#[test]
fn a_broken_archive_is_explained_on_stderr_and_not_to_the_agent() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("s1.jsonl");
    let prompt = json!({"type": "user", "message": {"role": "user", "content": "the port is 5150"}});
    fs::write(&transcript, format!("{prompt}\n")).unwrap();
    let inspect = json!({"name": "context_inspect", "arguments": {}});
    assert!(!pinned_call(tmp.path(), &transcript, &inspect).0);
    for file in fs::read_dir(tmp.path().join("sessions")).unwrap() {
        fs::write(file.unwrap().path(), "x".repeat(4096)).unwrap();
    }

    let cause = "file is not a database";
    for (tool, arguments) in [
        ("context_inspect", json!({})),
        ("context_search", json!({"query": "the port", "mode": "literal"})),
        ("context_read", json!({"event_seq": 1})),
    ] {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}});
        let pin = [
            "mcp",
            "--eval-session",
            "claude:s1",
            "--eval-transcript",
            transcript.to_str().unwrap(),
        ];
        let out = ctxctl(tmp.path(), &pin, format!("{call}\n").as_bytes());
        let (told, stderr) = (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        );
        assert!(
            told.contains("\"isError\":true") && told.contains("ctxctl doctor"),
            "{told}"
        );
        assert!(
            !told.contains(cause) && !told.to_lowercase().contains("sqlite"),
            "{told}"
        );
        assert!(stderr.contains(cause), "{stderr}");
    }
    let input = json!({"session_id": "s1", "transcript_path": transcript}).to_string();
    let stderr = complaint(tmp.path(), CLAUDE, input.as_bytes());
    assert!(
        stderr.starts_with("ctxctl: could not read the meter: ") && stderr.contains(cause),
        "{stderr}"
    );
}

/// Each harness shows a different amount of a result, and a replay can put one's session in front of another.
#[test]
fn a_pinned_session_s_trail_fits_what_its_reader_shows() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("t.jsonl");
    let calls: Vec<Value> = (0..200)
        .map(|n| {
            json!({"type": "tool_use", "id": format!("c{n}"), "name": "Edit",
                "input": {"file_path": format!("/repo/crates/some-crate/src/module/file_{n}.rs")}})
        })
        .collect();
    let row = json!({"type": "assistant", "message": {"role": "assistant", "content": calls}});
    fs::write(&transcript, format!("{row}\n")).unwrap();
    let trail = json!({"name": "context_inspect", "arguments": {"detail": "trail"}});
    let pin = [
        "--eval-session",
        "claude:s1",
        "--eval-transcript",
        transcript.to_str().unwrap(),
    ];
    let size = |reader: &[&str]| {
        let result = tool_result(tmp.path(), &[&pin, reader].concat(), &trail);
        result["content"][0]["text"].as_str().unwrap().len()
    };

    let claude = size(&[]);
    assert!(claude > 10_240, "{claude}");
    assert_eq!(size(&["--eval-reader", "claude"]), claude);
    assert!(size(&["--eval-reader", "agy"]) <= 10_240);
}

/// The plugin and the binary update separately, and exit code 2 would block every prompt.
#[test]
fn a_hook_event_from_a_newer_plugin_does_not_block_the_harness() {
    let tmp = TempDir::new().unwrap();
    for hook in [
        ["claude", "not-yet-known"],
        ["codex", "not-yet-known"],
        ["not-yet-known", ""],
    ] {
        assert!(complaint(tmp.path(), hook, b"{}").contains("not-yet-known"));
    }
    assert!(!ctxctl(tmp.path(), &["not-yet-known"], b"").status.success());
}

#[test]
fn an_archive_that_will_not_open_fails_a_command_but_not_a_hook() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("a-file");
    fs::write(&state_dir, "").unwrap();

    for hook in [CLAUDE, CODEX, AGY] {
        let stderr = complaint(&state_dir, hook, b"{}");
        assert!(
            stderr.starts_with("ctxctl: could not open the archive: "),
            "{hook:?}: {stderr}"
        );
    }
    assert!(!ctxctl(&state_dir, &["inspect"], b"").status.success());
}

#[test]
fn every_session_is_listed_with_the_rows_it_left_out_even_if_an_archive_is_broken() {
    let tmp = TempDir::new().unwrap();
    for id in ["s1", "s2"] {
        let transcript = tmp.path().join(format!("{id}.jsonl"));
        fs::write(&transcript, "{\"type\":\"new-row\"}\n{\n").unwrap();
        complaint(
            tmp.path(),
            CLAUDE,
            json!({"session_id": id, "transcript_path": transcript})
                .to_string()
                .as_bytes(),
        );
    }
    let list = || {
        let out = ctxctl(tmp.path(), &["inspect", "--json"], b"");
        assert!(out.status.success());
        let sessions: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let skipped: Vec<Value> = sessions.iter().map(|session| session["skipped_rows"].clone()).collect();
        (skipped, String::from_utf8(out.stderr).unwrap())
    };
    let counted = json!({"unrecognized": [{"kind": "new-row", "rows": 1}], "other_unrecognized": 0, "invalid": 1});
    assert_eq!(list(), (vec![counted.clone(), counted.clone()], String::new()));

    let archive = fs::read_dir(tmp.path().join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    fs::write(
        archive.path(),
        "not a database, though it is as long as a header needs to be",
    )
    .unwrap();
    let (mut skipped, stderr) = list();
    skipped.sort_by_key(Value::is_null);
    assert_eq!(skipped, [counted, Value::Null]);
    assert!(stderr.starts_with("ctxctl: claude:s"), "{stderr}");
}

#[test]
fn a_hook_that_runs_before_the_transcript_exists_has_nothing_to_report() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("s1.jsonl");
    let rollout = tmp.path().join("rollout-01a2a64c-1165-72c3-bb37-9a739ee1177b.jsonl");
    for (hook, input) in [
        (CLAUDE, json!({"session_id": "s1", "transcript_path": transcript})),
        (CODEX, json!({"session_id": "t1", "transcript_path": rollout})),
        (
            ["claude", "pre-compact"],
            json!({"session_id": "s1", "agent_id": "2", "transcript_path": transcript}),
        ),
        // Codex writes no transcript for `codex exec --ephemeral`.
        (CODEX, json!({"session_id": "t1", "transcript_path": null})),
        (
            AGY,
            json!({"conversationId": "c1", "invocationNum": 0, "artifactDirectoryPath": tmp.path()}),
        ),
    ] {
        assert_eq!(complaint(tmp.path(), hook, input.to_string().as_bytes()), "");
    }
}

/// A capture runs git several times, and a start after compaction has two uses for the result.
#[test]
fn a_session_start_looks_at_the_checkout_once() {
    let tmp = TempDir::new().unwrap();
    let log = tmp.path().join("git.log");
    let git = tmp.path().join("git");
    fs::write(&git, format!("#!/bin/sh\necho \"$@\" >> {}\nexit 1\n", log.display())).unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let rollout = tmp.path().join("rollout-01a2a64c-1165-72c3-bb37-9a739ee1177b.jsonl");
    let input = json!({"session_id": "s1", "source": "compact", "transcript_path": rollout, "cwd": tmp.path()});

    for harness in ["claude", "codex"] {
        let args = ["hook", harness, "session-start"];
        let path = [("PATH", tmp.path().as_os_str())];
        let out = ctxctl_with(&path, tmp.path(), &args, input.to_string().as_bytes());
        assert_eq!(String::from_utf8(out.stderr).unwrap(), "", "{harness}");
        let runs = fs::read_to_string(&log).unwrap();
        assert_eq!(runs.matches("rev-parse --git-dir").count(), 1, "{harness}: {runs}");
        fs::remove_file(&log).unwrap();
    }
}

#[test]
fn the_agy_meter_can_be_turned_off() {
    let tmp = TempDir::new().unwrap();
    let logs = tmp.path().join("c1/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let rows = include_str!("../../../tests/fixtures/transcripts/agy_sample.jsonl");
    fs::write(logs.join("transcript_full.jsonl"), rows).unwrap();
    let input = json!({"conversationId": "c1", "invocationNum": 0, "artifactDirectoryPath": tmp.path().join("c1")});
    for (setting, shown) in [("0", false), ("1", true)] {
        let env = [("CTXCTL_AGY_METER", OsStr::new(setting))];
        let args = ["hook", "agy", "pre-invocation"];
        let out = ctxctl_with(&env, tmp.path(), &args, input.to_string().as_bytes());
        assert_eq!(String::from_utf8(out.stdout).unwrap().contains("[ctx] turn"), shown);
    }
}
