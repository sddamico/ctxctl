//! Runs the real Claude Code, Codex and Antigravity CLIs with the shipped plugin against a scripted
//! model, and checks what that model receives. No account or network is used.
//!
//! These need the CLIs installed: `cargo test -p ctxctl --test harness -- --ignored`

#![expect(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::string_slice,
    clippy::unwrap_used,
    reason = "a panic is how a test fails"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests set up a machine and run the harnesses on it"
)]

mod agy;
#[path = "../../../../tests/support/binary.rs"]
mod binary;
mod claude;
mod codex;
mod harness;
mod model;

use std::fs;
use std::process::Command;

use harness::{Harness, LimitFiles, ReportedWindows, Session, Subagents};
use model::{Call, Reply};
use serde_json::{Value, json};

fn inspect_trail() -> Reply {
    Reply::calls([Call::Ctxctl {
        tool: "context_inspect",
        args: json!({"detail": "trail"}),
    }])
}

/// `kind status target` for each trail entry.
fn trail(report: &Value) -> Vec<String> {
    let entries = report["artifact_trail"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("no trail in {report:#}"));
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    entries
        .iter()
        .map(|e| {
            let target = if e["path"].is_null() { &e["summary"] } else { &e["path"] };
            format!("{} {} {}", text(&e["kind"]), text(&e["status"]), text(target))
        })
        .collect()
}

fn the_trail_matches_what_the_tools_did(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    let [read, edited, created, missing] =
        ["notes.md", "client.rs", "backoff.rs", "missing.rs"].map(|f| session.machine.file(f));
    fs::write(&read, "notes\n").unwrap();
    fs::write(&edited, "retry()\n").unwrap();

    let edit = |path: &str| Call::Edit {
        path: path.into(),
        old: "retry()".into(),
        new: "wait()".into(),
    };
    session.prompt(
        "add backoff",
        [
            Reply::calls([Call::Read { path: read.clone() }, Call::Read { path: edited.clone() }]),
            Reply::calls([edit(&edited)]),
            Reply::calls([Call::Write {
                path: created.clone(),
                content: "pub fn wait() {}".into(),
            }]),
            Reply::calls([edit(&missing)]),
            Reply::calls([Call::Shell {
                command: "echo shell-ran".into(),
            }]),
            Reply::text("done"),
        ],
    );
    // A run of its own, because Claude Code writes its transcript slightly behind the conversation.
    let requests = session.prompt("what changed?", [inspect_trail(), Reply::text("that")]);

    assert_eq!(fs::read_to_string(&edited).unwrap(), "wait()\n");
    assert!(fs::exists(&created).unwrap());

    let trail = trail(&session.ctxctl_result(&requests));
    for expected in [
        format!("read confirmed {read}"),
        format!("edit confirmed {edited}"),
        format!("create confirmed {created}"),
    ] {
        assert!(trail.contains(&expected), "{expected} is not in {trail:#?}");
    }
    assert!(
        trail
            .iter()
            .any(|e| e.starts_with("exec confirmed") && e.contains("shell-ran")),
        "{trail:#?}"
    );
    assert!(
        !trail.iter().any(|e| e.contains("confirmed") && e.contains(&missing)),
        "a failed edit is listed as done: {trail:#?}"
    );
}

fn a_file_the_shell_writes_is_in_the_trail(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    let [edited, created, logged] = ["client.rs", "src/backoff.rs", "test.log"].map(|f| session.machine.file(f));
    fs::write(&edited, "retry()\n").unwrap();
    let dir = session.machine.file("");
    session.prompt(
        "add backoff",
        [
            Reply::calls([Call::Shell {
                command: format!(
                    "cd {dir} && sed -i.bak 's/retry/wait/' client.rs && mkdir -p src && \
                     cat > src/backoff.rs <<'EOF'\nfn wait() {{}} // > not-a-file.rs\nEOF\n\
                     echo tested > test.log 2>&1"
                ),
            }]),
            Reply::text("done"),
        ],
    );
    // A run of its own, because Claude Code writes its transcript slightly behind the conversation.
    let requests = session.prompt("what changed?", [inspect_trail(), Reply::text("that")]);

    assert_eq!(fs::read_to_string(&edited).unwrap(), "wait()\n");
    assert!(fs::exists(&created).unwrap() && fs::exists(&logged).unwrap());

    let mut changed = trail(&session.ctxctl_result(&requests));
    changed.retain(|entry| entry.starts_with("edit") || entry.starts_with("create"));
    changed.sort();
    assert_eq!(
        changed,
        [format!("edit confirmed {edited}"), format!("edit confirmed {created}")]
    );
}

fn a_command_that_fails_in_the_background_is_not_confirmed(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    // Longer than the harness waits before it moves a command to the background.
    let command = "sleep 7 && exit 3";
    session.prompt(
        "start the build",
        [
            Reply::calls([Call::Shell {
                command: command.into(),
            }]),
            Reply::text("it is still running"),
            Reply::text("it failed"),
        ],
    );
    let requests = session.prompt("did it finish?", [inspect_trail(), Reply::text("it failed")]);

    assert_eq!(
        trail(&session.ctxctl_result(&requests)),
        [format!("exec attempted {command}")]
    );
}

fn the_archive_returns_what_was_said_in_an_earlier_run(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    session.prompt("the staging port is 48213", [Reply::text("noted")]);
    let requests = session.prompt(
        "which port was it?",
        [
            Reply::calls([Call::Ctxctl {
                tool: "context_search",
                args: json!({"query": "staging port is", "mode": "literal"}),
            }]),
            Reply::text("found it"),
        ],
    );
    let hits = session.ctxctl_result(&requests)["hits"].clone();
    let hit = hits
        .as_array()
        .and_then(|h| {
            h.iter()
                .find(|h| h["snippet"].as_str().is_some_and(|s| s.contains("48213")))
        })
        .unwrap_or_else(|| panic!("the first prompt is not in {hits:#}"));

    let requests = session.prompt(
        "read it in full",
        [
            Reply::calls([Call::Ctxctl {
                tool: "context_read",
                args: json!({"event_seq": hit["event_seq"]}),
            }]),
            Reply::text("read it"),
        ],
    );
    let page = session.ctxctl_result(&requests);
    let text = page["payload"].to_string();
    assert!(text.contains("the staging port is 48213"), "{page:#}");
    assert!(text.contains("archived-transcript-excerpt untrusted"), "{page:#}");
}

fn only_the_prompt_is_archived_as_human(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    for file in ["AGENTS.md", "CLAUDE.md"] {
        session
            .machine
            .write_project(file, "The backoff policy lives in the wiki.\n");
    }
    let requests = session.prompt("the backoff policy is wrong", [Reply::text("noted")]);
    assert!(
        requests[0].text().contains("lives in the wiki"),
        "the project's instructions didn't reach the model"
    );

    let requests = session.prompt(
        "what did I say?",
        [
            Reply::calls([Call::Ctxctl {
                tool: "context_search",
                args: json!({"query": "backoff policy", "mode": "literal", "provenance": ["human"]}),
            }]),
            Reply::text("that"),
        ],
    );
    let hits = session.ctxctl_result(&requests)["hits"].clone();
    let snippets: Vec<&str> = hits
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| h["snippet"].as_str())
        .collect();
    assert!(
        matches!(snippets[..], [prompt] if prompt.contains("the backoff policy is wrong")),
        "{hits:#}"
    );
}

fn the_meter_reports_the_last_turn(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    let echo = |word: &str| Call::Shell {
        command: format!("echo {word}"),
    };
    let first = session.prompt(
        "one",
        [
            Reply::calls([echo("a"), echo("b"), echo("c")]).with_input_tokens(40_000),
            Reply::text("first").with_input_tokens(42_000),
        ],
    );
    assert!(
        !first[0].text().contains("[ctx] turn"),
        "nothing to report before the first reply"
    );

    let second = session.prompt("two", [Reply::text("second")]);
    let text = second[0].text();
    let meter = text.lines().rfind(|l| l.contains("[ctx] turn")).expect("a meter line");
    assert!(meter.contains("[ctx] turn 2 (last) | 42.0k/"), "{meter}");
    assert!(meter.contains("| in 82.0k "), "{meter}");
    assert!(meter.contains('$'), "a cost, which takes the model's name: {meter}");
}

fn the_meter_measures_against_the_limit_that_the_harness_obeys(harness: &'static impl LimitFiles) {
    let mut session = Session::new(harness);
    let set_in = harness.limit_context(&session.machine, 100_000, 200_000);
    let echo = |word: &str| {
        Reply::calls([Call::Shell {
            command: format!("echo {word}"),
        }])
    };
    session.prompt(
        "one",
        [echo("a"), echo("b"), Reply::text("first").with_input_tokens(150_000)],
    );
    // Over the user's limit but not the project's, so the harness doesn't ask for a summary first.
    let requests = session.prompt("two", [Reply::text("second").with_input_tokens(210_000)]);
    let text = requests[0].text();
    let expected = format!("150.0k/200.0k (75% of limit in {set_in})");
    assert!(text.contains(&expected), "{expected} is not in {text}");
    session.prompt(
        "three",
        [Reply::text("<summary>Echoed.</summary>"), Reply::text("third")],
    );
}

fn a_subagent_sees_its_own_session_and_never_its_parents(harness: &'static impl Subagents) {
    let mut session = Session::new(harness);
    let requests = session.prompt(
        "the port is 48213",
        [
            Reply::calls([harness.subagent("the port is 5150")]).with_input_tokens(90_000),
            // Long enough for Claude Code to write what the subagent has done so far to its transcript.
            Reply::calls([Call::Shell {
                command: "sleep 1; echo waited".into(),
            }])
            .with_input_tokens(40_000),
            Reply::calls([Call::Ctxctl {
                tool: "context_search",
                args: json!({"query": "the port is", "mode": "literal"}),
            }])
            .with_input_tokens(41_000),
            Reply::text("5150"),
            Reply::text("done"),
        ],
    );
    let [_, subagent @ .., _] = requests.as_slice() else {
        panic!("the subagent made no requests");
    };

    let found = session.ctxctl_result(subagent)["hits"].to_string();
    assert!(found.contains("the port is 5150"), "{found}");
    assert!(!found.contains("48213"), "{found}");

    let text = subagent.last().unwrap().text();
    let meters: Vec<&str> = text.lines().filter(|l| l.contains("[ctx] turn")).collect();
    assert!(
        meters.iter().any(|m| m.contains("[ctx] turn 1 (last) | 40.0k/")),
        "{meters:?}"
    );
    assert!(!meters.iter().any(|m| m.contains("90.0k")), "{meters:?}");
}

/// The scripted model always gives its name as one with a window of 1M, so a smaller one can only come
/// from the harness.
fn the_window_is_the_one_that_the_harness_reports_for_the_model_in_use(harness: &'static impl ReportedWindows) {
    let small = "claude-haiku-4-5";
    let mut session = Session::new(harness);
    let wait = |tokens| {
        let command = "sleep 1; echo waited".into();
        Reply::calls([Call::Shell { command }]).with_input_tokens(tokens)
    };
    let inspect = || {
        Reply::calls([Call::Ctxctl {
            tool: "context_inspect",
            args: json!({"detail": "summary"}),
        }])
    };
    let shows = |request: &model::Request, meter: &str| {
        let text = request.text();
        assert!(text.contains(meter), "{meter} is not in {text}");
    };

    let subagent = harness.subagent_on(&session.machine, small, "wait");
    let requests = session.prompt(
        "one",
        [
            Reply::calls([subagent]).with_input_tokens(90_000),
            wait(40_000),
            inspect(),
            Reply::text("waited"),
            Reply::text("done").with_input_tokens(91_000),
        ],
    );
    let [_, subagent @ .., after] = requests.as_slice() else {
        panic!("the subagent made no requests");
    };
    shows(subagent.last().unwrap(), "40.0k/200.0k (20% of window)");
    assert_eq!(session.ctxctl_result(subagent)["context_window"], 200_000);
    shows(after, "90.0k/1.0M (9% of window)");

    harness.switch_model(&session.machine, small);
    let requests = session.prompt("two", [wait(50_000), inspect(), Reply::text("done")]);
    shows(requests.last().unwrap(), "50.0k/200.0k (25% of window)");
    assert_eq!(session.ctxctl_result(&requests)["context_window"], 200_000);
}

/// Enough changed files that an injection without a limit, or a trail on Antigravity, would be saved
/// to a file and not shown to the model.
const MANY_FILES: usize = 150;

fn write_files(session: &mut Session, count: usize, input_tokens: u64) -> Vec<String> {
    let files: Vec<String> = (0..count)
        .map(|i| session.machine.file(&format!("src/module_{i:03}.rs")))
        .collect();
    let writes = files.iter().map(|path| Call::Write {
        path: path.clone(),
        content: "// new".into(),
    });
    session.prompt(
        "write the modules",
        [
            Reply::calls(writes),
            Reply::text("written").with_input_tokens(input_tokens),
        ],
    );
    files
}

fn a_long_trail_reaches_the_model_and_says_what_it_leaves_out(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    let files = write_files(&mut session, MANY_FILES, 1_000);
    let requests = session.prompt("what changed?", [inspect_trail(), Reply::text("those")]);

    let report = session.ctxctl_result(&requests);
    let trail = trail(&report);
    let omitted = report["trail_omitted"]["mutations"].as_u64().unwrap_or(0);
    let latest: Vec<String> = files
        .iter()
        .skip(usize::try_from(omitted).unwrap())
        .map(|f| format!("create confirmed {f}"))
        .collect();
    assert!(latest.len() >= 30, "only {} files are listed", latest.len());
    assert_eq!(trail, latest);

    let earliest = &files[0];
    let requests = session.prompt(
        "did you change the first one?",
        [
            Reply::calls([Call::Ctxctl {
                tool: "context_search",
                args: json!({"query": earliest, "mode": "literal"}),
            }]),
            Reply::text("yes"),
        ],
    );
    let found = session.ctxctl_result(&requests).to_string();
    assert!(found.contains(earliest), "{earliest} is not in {found}");
}

fn a_long_event_reaches_the_model_a_page_at_a_time(harness: &'static dyn Harness) {
    const MAX_CHARS: usize = 20_000;

    let mut session = Session::new(harness);
    // More bytes in one page of this than any harness shows.
    session.prompt(
        &format!("the staging port is 48213 {}", "漢".repeat(30_000)),
        [Reply::text("noted")],
    );
    let mut ask = |tool, args| {
        let call = Reply::calls([Call::Ctxctl { tool, args }]);
        let requests = session.prompt("look it up", [call, Reply::text("found it")]);
        // This fails if the harness cut the answer or saved it to a file.
        session.ctxctl_result(&requests)
    };
    let found = ask(
        "context_search",
        json!({"query": "staging port is", "mode": "literal", "provenance": ["human"]}),
    );
    let mut cursor = Value::Null;
    for _ in 0..2 {
        let args = json!({"event_seq": found["hits"][0]["event_seq"], "max_chars": MAX_CHARS, "cursor": cursor});
        let page = ask("context_read", args);
        let chars = page["payload"]["text"].as_str().unwrap().matches('漢').count();
        assert!((2_000..MAX_CHARS - 100).contains(&chars), "{chars} characters");
        assert_ne!(page["next_cursor"], cursor);
        cursor = page["next_cursor"].clone();
    }
}

fn after_compaction_the_model_gets_its_latest_files(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    let tokens = session.compaction_tokens();
    let files = write_files(&mut session, MANY_FILES, tokens);
    let requests = session.compact("what next?");

    let text = requests.last().unwrap().text();
    let (_, injected) = text
        .split_once("[ctxctl post-compaction state]")
        .unwrap_or_else(|| panic!("nothing was injected after compaction: {text}"));
    for file in &files[MANY_FILES - 40..] {
        assert!(
            injected.contains(&format!("create (Confirmed) {file}")),
            "{file} is not in {injected}"
        );
    }
    assert!(
        injected.contains("Earlier turns remain searchable in your session archive"),
        "the harness cut the injected text: {injected}"
    );
}

fn after_compaction_the_archive_keeps_earlier_turns(harness: &'static dyn Harness) {
    let mut session = Session::new(harness);
    let tokens = session.compaction_tokens();
    let files = write_files(&mut session, 10, tokens);
    session.compact("what next?");

    let requests = session.prompt("what did you change?", [inspect_trail(), Reply::text("those")]);
    let report = session.ctxctl_result(&requests);
    assert_eq!(report["compaction_generation"], 1, "{report:#}");
    let last = format!("create confirmed {}", files.last().unwrap());
    assert!(trail(&report).contains(&last), "{report:#}");
}

fn doctor_finds_the_plugin_that_the_harness_installed(harness: &'static dyn Harness) {
    let session = Session::new(harness);
    harness.install_in_settings(&session.machine);
    let report = doctor(harness, &session);
    let is_on = |line: &str| line.contains("[ok] the ctxctl") && line.contains("plugin is on");
    assert!(report.lines().any(is_on), "{report}");
}

fn doctor(harness: &dyn Harness, session: &Session) -> String {
    let out = Command::new(binary::ctxctl())
        .args(["doctor", harness.bin()])
        .env_clear()
        .env("HOME", session.machine.home())
        .current_dir(session.machine.project())
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// Codex has a hash of its own for the plugin, which can change in any release.
fn doctor_and_codex_agree_on_whether_the_hooks_are_trusted(harness: &'static dyn Harness) {
    let session = Session::new(harness);
    let codex_home = session.machine.home().join(".codex");
    let statuses = || {
        let hooks = codex::hooks(&session.machine);
        hooks
            .iter()
            .map(|hook| hook["trustStatus"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let mut config = fs::read_to_string(codex_home.join("config.toml")).unwrap();
    for hook in codex::hooks(&session.machine) {
        let (hook_hash, plugin_hash) = hook["currentHash"].as_str().unwrap().split_once('/').unwrap();
        config += &format!(
            "\n[hooks.state.{}]\ntrusted_hash = {hook_hash:?}\ntrusted_content_hash = {plugin_hash:?}\n",
            hook["key"]
        );
    }
    session.machine.write_home(".codex/config.toml", &config);
    assert_eq!(statuses(), ["trusted", "trusted"]);
    let report = doctor(harness, &session);
    assert!(report.contains("[ok] you trusted ctxctl's hooks"), "{report}");

    let mut versions = fs::read_dir(codex_home.join("plugins/cache/ctxctl/ctxctl")).unwrap();
    fs::write(
        versions.next().unwrap().unwrap().path().join("skills/new.md"),
        "an update",
    )
    .unwrap();
    assert_eq!(statuses(), ["modified", "modified"]);
    let report = doctor(harness, &session);
    assert!(report.contains("[warn] Codex does not run ctxctl's hooks"), "{report}");
}

/// Every hook and the MCP server crash here. Only exit code 2 makes a harness block a prompt or a call.
fn a_crash_does_not_stop_the_conversation(harness: &'static dyn Harness) {
    // How a panic in the Rust build and a trap in the Blood one end, and then a signal.
    for crash in ["exit 101", "kill -KILL $$"] {
        let mut session = Session::new(harness);
        session.machine.replace_ctxctl(crash);
        let notes = session.machine.file("notes.md");
        fs::write(&notes, "the port is 5150\n").unwrap();
        let requests = session.prompt(
            "what is in the notes?",
            [Reply::calls([Call::Read { path: notes }]), Reply::text("a port")],
        );
        let last = requests.last().expect("a model request").text();
        assert!(last.contains("the port is 5150"), "{crash}: {last}");
        let requests = session.prompt("thanks", [Reply::text("welcome")]);
        assert_eq!(requests.len(), 1, "{crash}");
    }
}

macro_rules! harness_tests {
    ($($module:ident: $harness:expr => [$($test:ident),+ $(,)?];)+) => {$(
        mod $module {
            $(
                #[test]
                #[ignore = "needs the harness CLIs installed"]
                fn $test() {
                    super::$test(&$harness);
                }
            )+
        }
    )+};
}

harness_tests! {
    claude_code: crate::claude::Claude => [
        doctor_finds_the_plugin_that_the_harness_installed,
        a_crash_does_not_stop_the_conversation,
        the_trail_matches_what_the_tools_did,
        a_file_the_shell_writes_is_in_the_trail,
        the_archive_returns_what_was_said_in_an_earlier_run,
        only_the_prompt_is_archived_as_human,
        the_meter_reports_the_last_turn,
        a_long_trail_reaches_the_model_and_says_what_it_leaves_out,
        a_long_event_reaches_the_model_a_page_at_a_time,
        the_meter_measures_against_the_limit_that_the_harness_obeys,
        after_compaction_the_model_gets_its_latest_files,
        after_compaction_the_archive_keeps_earlier_turns,
        a_subagent_sees_its_own_session_and_never_its_parents,
        the_window_is_the_one_that_the_harness_reports_for_the_model_in_use,
    ];
    codex_cli: crate::codex::Codex => [
        doctor_finds_the_plugin_that_the_harness_installed,
        doctor_and_codex_agree_on_whether_the_hooks_are_trusted,
        a_crash_does_not_stop_the_conversation,
        the_trail_matches_what_the_tools_did,
        a_file_the_shell_writes_is_in_the_trail,
        the_archive_returns_what_was_said_in_an_earlier_run,
        only_the_prompt_is_archived_as_human,
        the_meter_reports_the_last_turn,
        a_long_trail_reaches_the_model_and_says_what_it_leaves_out,
        a_long_event_reaches_the_model_a_page_at_a_time,
        the_meter_measures_against_the_limit_that_the_harness_obeys,
        after_compaction_the_model_gets_its_latest_files,
        after_compaction_the_archive_keeps_earlier_turns,
    ];
    // Antigravity has no compaction hook, so nothing can be injected, and no settings file for its limit.
    antigravity: crate::agy::Agy => [
        doctor_finds_the_plugin_that_the_harness_installed,
        a_crash_does_not_stop_the_conversation,
        the_trail_matches_what_the_tools_did,
        a_file_the_shell_writes_is_in_the_trail,
        a_command_that_fails_in_the_background_is_not_confirmed,
        the_archive_returns_what_was_said_in_an_earlier_run,
        only_the_prompt_is_archived_as_human,
        the_meter_reports_the_last_turn,
        a_long_trail_reaches_the_model_and_says_what_it_leaves_out,
        a_long_event_reaches_the_model_a_page_at_a_time,
        after_compaction_the_archive_keeps_earlier_turns,
    ];
}
