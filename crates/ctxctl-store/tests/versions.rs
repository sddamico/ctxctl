//! An archive is rebuilt only when a version it was made with goes up. So the same input must give the
//! same result until that version does, and `tests/golden/` holds the results of the versions in use.

#![expect(
    clippy::disallowed_methods,
    clippy::panic,
    clippy::unwrap_used,
    reason = "a test reads and writes files, and fails with a panic"
)]

use std::path::Path;
use std::{env, fs};

use ctxctl_domain::{EventPayload, Harness, REDACTOR_VERSION, Redactor};
use ctxctl_transcript::{ParsedEvent, parse_line, parser_version};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const TESTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests");
const UPDATE: &str = "UPDATE_GOLDEN=1 cargo test -p ctxctl-store --test versions";

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Golden {
    version: u32,
    cases: Vec<Case>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Case {
    input: String,
    output: Value,
}

/// Runs every recorded input again, even one that has since left `inputs`, and refuses to record another
/// result for it under the same version.
fn check(name: &str, constant: &str, version: u32, inputs: &[String], run: impl Fn(&str) -> Value) {
    let file = format!("golden/{name}.json");
    let path = Path::new(TESTS).join(&file);
    let recorded = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("tests/{file}: {e}. Restore it from git. Only a new harness starts at version 0 with no cases")
    });
    let recorded: Golden = serde_json::from_str(&recorded).unwrap();
    assert!(
        version >= recorded.version,
        "{constant} went down from {} to {version}",
        recorded.version
    );
    let changed = recorded.cases.iter().find(|case| run(&case.input) != case.output);
    if let Some(Case { input, output }) = changed
        && version == recorded.version
    {
        panic!(
            "{constant} is still {version}, but this input gives another result. Raise {constant}, then run \
             `{UPDATE}`.\ninput: {input}\nwas: {output:#}\nnow: {:#}",
            run(input)
        );
    }

    let current = Golden {
        version,
        cases: inputs
            .iter()
            .map(|input| Case {
                input: input.clone(),
                output: run(input),
            })
            .collect(),
    };
    if current == recorded {
        return;
    }
    assert!(
        env::var_os("UPDATE_GOLDEN").is_some(),
        "tests/{file} is out of date. Run `{UPDATE}`"
    );
    fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&current).unwrap())).unwrap();
}

/// What an archive takes from a row. It names each field, so that moving one to another type changes nothing here.
fn describe(event: ParsedEvent) -> Value {
    let payload = match event.payload {
        EventPayload::Text { text } => json!({ "text": text }),
        EventPayload::Image { media_type, .. } => json!({ "image": media_type }),
        EventPayload::Truncated {
            preview,
            original_bytes,
        } => json!({ "truncated": preview, "original_bytes": original_bytes }),
        other @ (EventPayload::Binary { .. } | EventPayload::Unknown { .. }) => json!(other),
    };
    let confirmations = event.confirmations.iter().map(|c| json!([c.call_id, c.is_error]));
    json!({
        "provenance": event.provenance.as_str(),
        "payload": payload,
        "indexed": event.text_for_index,
        "tool_name": event.tool_name,
        "effects": event.tool_effects,
        "confirmations": confirmations.collect::<Vec<_>>(),
        "is_compaction_boundary": event.is_compaction_boundary,
        "model": event.model,
        "usage": event.usage.map(|reply| json!({ "reply": reply.reply_id, "tokens": reply.usage })),
        "context_window": event.context_window,
    })
}

/// The rows of a harness's fixtures, and its record of some shell commands.
fn transcript_rows(harness: Harness) -> Vec<String> {
    let name = harness.as_str();
    let mut fixtures: Vec<_> = fs::read_dir(Path::new(TESTS).join("fixtures"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let file = path.file_name().unwrap().to_string_lossy();
            file.starts_with(name) && !file.ends_with("_hooks.jsonl")
        })
        .collect();
    fixtures.sort();
    let mut rows: Vec<String> = fixtures
        .iter()
        .flat_map(|path| {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();

    let commands = [
        "cat > src/a.rs <<'EOF'\nfn a() {}\nEOF",
        "jq . a.json | tee -a b.json c.json | head",
        "sed -i.bak -e 's/a/b/' x.rs y.rs",
        "cp a.rs /tmp/b.rs && mv -f x.md y.md docs/",
        "cd ~/other && D=/tmp/x; echo x > \"$D/a.txt\"",
        "python3 - <<'EOF'\nfrom pathlib import Path\nPath('a.py').write_text('x')\nEOF",
        "cargo test 2>&1 | tee test.log",
        "make || echo failed > a.txt",
    ];
    rows.extend(commands.map(|command| {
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
    }));
    rows
}

#[test]
fn a_parser_reads_a_row_the_same_way_until_its_version_goes_up() {
    for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
        let name = harness.as_str();
        check(
            name,
            &format!("parser_version({name})"),
            parser_version(harness),
            &transcript_rows(harness),
            |row| match parse_line(harness, row) {
                Ok(event) => event.map_or(Value::Null, describe),
                Err(e) => json!({ "error": e.to_string() }),
            },
        );
    }
}

#[test]
fn a_text_is_redacted_the_same_way_until_the_version_goes_up() {
    let prefixes = [
        "sk-ant-",
        "sk-proj-",
        "sk-",
        "ghp_",
        "gho_",
        "ghr_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "AKIA",
        "ASIA",
        "AIza",
        "xapp-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
        "BEARER_",
    ];
    let mut texts: Vec<String> = prefixes.map(|prefix| format!("use {prefix}fakefakefakefake.")).to_vec();
    let key_line = "MIIEpAIBAAKCAQEA".repeat(4);
    texts.push(format!(
        "a\n-----BEGIN RSA PRIVATE KEY-----\n{key_line}\n-----END RSA PRIVATE KEY-----\nb"
    ));
    texts.push(format!("1\t-----BEGIN PRIVATE KEY-----\n2\t{key_line}\n3\tcut"));
    texts.extend(
        [
            "Authorization: Bearer hunter2hunter2",
            "Bearer of bad news",
            "Authorization: Basic c2FtOmh1bnRlcjJodW50ZXIy",
            "AUTH='Basic c2FtOnBhc3M='",
            "Authorization: Basic authentication is off",
            "postgres://sam:pw@db:5432/app",
            "http://localhost:3000/@me",
            "password='correct horse' api_key: hunter2hunter2, x-api-key=short",
            "AWS_SECRET_ACCESS_KEY=hunter2hunter2 PGPASSWORD=hunter2hunter2 MYSQL_PWD=hunter2hunter2",
            "token: \"client_secret\": \"hunter2hunter2\"",
            "password=x&token: hunter2hunter2",
            "TOKEN=$TOKEN PWD=/home/sam/project secret=[a]",
            r#"{"content":"USER=sam\npassword=hunter2hunter2\nPORT=80"}"#,
            r#"{"content":"{\"password\": \"hunter2\\\"hunter2\", \"user\": \"sam\"}"}"#,
            "src/auth/token.rs:88 reads the token from the keychain",
        ]
        .map(str::to_string),
    );
    check("redactor", "REDACTOR_VERSION", REDACTOR_VERSION, &texts, |text| {
        json!(Redactor.redact(text))
    });
}
