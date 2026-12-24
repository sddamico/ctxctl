//! Runs `ctxctl hook` the way a harness does, and checks its exit code, answer and stderr.

#![expect(clippy::unwrap_used, reason = "a panic is how a test fails")]

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::json;
use tempfile::TempDir;

const CLAUDE: [&str; 2] = ["claude", "post-tool-batch"];
const CODEX: [&str; 2] = ["codex", "user-prompt-submit"];
const AGY: [&str; 2] = ["agy", "pre-invocation"];

fn ctxctl(state_dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ctxctl"))
        .args(args)
        .env_clear()
        .env("HOME", state_dir)
        .env("CTXCTL_STATE_DIR", state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

/// What the hook printed on stderr, once it has let the harness carry on.
fn complaint(state_dir: &Path, hook: [&str; 2], stdin: &[u8]) -> String {
    let out = ctxctl(state_dir, &["hook", hook[0], hook[1]], stdin);
    assert!(out.status.success(), "{hook:?}: {}", out.status);
    assert_eq!(out.stdout, b"{}\n", "{hook:?}");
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
        (CODEX, json!({"transcript_path": null}), "session_id"),
        (AGY, json!({"conversationId": "c1"}), "invocationNum"),
        (AGY, json!({"invocationNum": 0}), "conversationId"),
        (
            AGY,
            json!({"invocationNum": 0, "conversationId": "c1"}),
            "transcriptPath",
        ),
    ] {
        let stderr = complaint(tmp.path(), hook, input.to_string().as_bytes());
        assert_eq!(stderr, format!("ctxctl: the hook's input has no usable `{field}`\n"));
    }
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
fn a_hook_that_runs_before_the_transcript_exists_has_nothing_to_report() {
    let tmp = TempDir::new().unwrap();
    let transcript = tmp.path().join("s1.jsonl");
    for (hook, input) in [
        (CLAUDE, json!({"session_id": "s1", "transcript_path": transcript})),
        (CODEX, json!({"session_id": "t1", "transcript_path": transcript})),
        (
            AGY,
            json!({"conversationId": "c1", "invocationNum": 0, "transcriptPath": transcript}),
        ),
    ] {
        assert_eq!(complaint(tmp.path(), hook, input.to_string().as_bytes()), "");
    }
}
