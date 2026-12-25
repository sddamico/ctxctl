#![expect(clippy::panic, clippy::unwrap_used, reason = "a panic is how a test fails")]

use ctxctl_domain::{Harness, ToolEffect};
use ctxctl_transcript::{ParseOutcome, parse_line};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::property_test;
use proptest::sample::select;
use serde_json::json;

/// The files a command changes when it runs in `/repo`.
fn changed_files(command: &str) -> Vec<String> {
    let row = json!({"type": "assistant", "cwd": "/repo", "message": {"content": [
        {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": command}}]}});
    let ParseOutcome::Event(event, _) = parse_line(Harness::Claude, &row.to_string()).unwrap() else {
        panic!("{command:?} is no event");
    };
    let effects = event.tool_effects.into_iter().map(|(_, effect)| effect);
    effects
        .filter_map(|effect| match effect {
            ToolEffect::Edit { path, .. } | ToolEffect::Create { path, .. } => Some(path),
            ToolEffect::Read { .. } | ToolEffect::Exec { .. } => None,
        })
        .collect()
}

/// Pieces of commands that write files, in any order.
fn shell_text() -> impl Strategy<Value = String> {
    let fragments = vec![
        "echo x > a.txt",
        "cat >> b.txt",
        "tee c.txt",
        "sed -i s/a/b/ d.txt",
        "cp a.rs e.rs",
        "python3 - <<'PY'\n",
        "python3 -c",
        "open('f.txt', 'w')",
        "Path('g.txt').write_text(s)",
        "p = 'h.txt'",
        "PY\n",
        "<<END\n",
        "END\n",
        "cd /x",
        "cd",
        "$x",
        "${x",
        "x=/y",
        "$(",
        "`",
        ")",
        "(",
        "((",
        "[[",
        "]]",
        "{",
        "}",
        "&&",
        "||",
        "|",
        ";",
        "if",
        "then",
        "fi",
        "for x in",
        "do",
        "done",
        "case",
        "esac",
        "'",
        "\"",
        "\\",
        "\n",
        "#",
        ">",
        ">&",
        "2>&1",
        "é",
        "~/",
    ];
    vec(
        prop_oneof![4 => select(fragments).prop_map(str::to_string), 1 => any::<String>()],
        0..12,
    )
    .prop_map(|words| words.join(" "))
}

#[property_test(config = ProptestConfig { cases: 2_000, ..ProptestConfig::default() })]
fn any_command_gives_only_absolute_paths(#[strategy = shell_text()] command: String) {
    for path in changed_files(&command) {
        prop_assert!(
            path.starts_with('/') && !path.contains("/../"),
            "{path:?} from {command:?}"
        );
    }
}

#[property_test(config = ProptestConfig { cases: 2_000, ..ProptestConfig::default() })]
fn text_a_command_only_quotes_names_no_file(#[strategy = shell_text()] text: String) {
    let single = text.replace('\'', "");
    let mut double = String::new();
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            double.push('\\');
        }
        double.push(c);
    }
    let comment = text.replace('\n', " ");
    for command in [
        format!("echo '{single}'; true"),
        format!("echo \"{double}\"; true"),
        format!("cat <<'LAST_LINE'\n{text}\nLAST_LINE\ntrue"),
        format!("true # {comment}"),
    ] {
        prop_assert_eq!(changed_files(&command), Vec::<String>::new(), "from {:?}", command);
    }
}

#[property_test(config = ProptestConfig { cases: 1_000, ..ProptestConfig::default() })]
fn a_quoted_file_name_is_read_exactly(#[strategy = "[a-zé *?$&|;<>(){}\"#!`~-]{1,12}"] name: String) {
    let expected = vec![format!("/repo/_{name}")];
    let escaped: String = name.chars().flat_map(|c| ['\\', c]).collect();
    for command in [
        format!("echo x > '_{name}'"),
        format!("echo x > _{escaped}"),
        format!("cat <<'END' | tee _'{name}'\nbody\nEND"),
        format!("sed -i s/a/b/ '_{name}'"),
    ] {
        prop_assert_eq!(&changed_files(&command), &expected, "from {:?}", command);
    }
}
