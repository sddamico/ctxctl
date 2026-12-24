use ctxctl_domain::{ArtifactTrail, PolicyLimits, PostCompactContext, ToolEffect, WorkspaceSnapshot};

/// What a hook tells the model after its harness compacts or clears a session.
pub fn post_compaction_message(context: &PostCompactContext, limits: PolicyLimits) -> String {
    let mut footer = Vec::new();
    if let Some(snapshot) = &context.workspace {
        footer.push(format!(
            "Workspace Snapshot (shared checkout, not attributed to this session): {}",
            workspace(snapshot)
        ));
    }
    footer.push(
        "Earlier turns remain searchable in your session archive — use context_search and context_read instead of guessing."
            .to_string(),
    );

    let mut lines = vec!["[ctxctl post-compaction state]".to_string()];
    if !context.trail.entries.is_empty() {
        lines.push("Session Artifact Trail (tool effects from this session only):".to_string());
        let used: usize = lines.iter().chain(&footer).map(|line| line_bytes(line)).sum();
        lines.extend(trail_lines_within(
            &context.trail,
            limits.post_compact_max_bytes.saturating_sub(used),
            limits.post_compact_max_reads,
            limits.post_compact_max_execs,
        ));
    }
    lines.extend(footer);
    lines.join("\n")
}

/// The latest entries as markdown bullets, with a count of each kind left out.
pub fn trail_lines(trail: &ArtifactTrail, max_mutations: usize, max_reads: usize, max_execs: usize) -> Vec<String> {
    let (bounded, omitted) = trail.bounded(max_mutations, max_reads, max_execs);
    let mut lines = Vec::new();
    let mut emitted_mut_note = false;
    let mut emitted_read_note = false;

    for eff in &bounded.entries {
        if !eff.is_mutation() && !emitted_mut_note && omitted.mutations > 0 {
            lines.push(format!(
                "- (+{} earlier edited/created files in archive)",
                omitted.mutations
            ));
            emitted_mut_note = true;
        }
        if matches!(eff, ToolEffect::Exec { .. }) && !emitted_read_note && omitted.reads > 0 {
            lines.push(format!("- (+{} earlier read files in archive)", omitted.reads));
            emitted_read_note = true;
        }
        lines.push(bullet(eff));
    }
    if !emitted_mut_note && omitted.mutations > 0 {
        lines.push(format!(
            "- (+{} earlier edited/created files in archive)",
            omitted.mutations
        ));
    }
    if !emitted_read_note && omitted.reads > 0 {
        lines.push(format!("- (+{} earlier read files in archive)", omitted.reads));
    }
    if omitted.execs > 0 {
        lines.push(format!("- (+{} earlier exec commands in archive)", omitted.execs));
    }
    lines
}

/// As many of the latest file changes as fit in `max_bytes` alongside the latest reads and execs.
fn trail_lines_within(trail: &ArtifactTrail, max_bytes: usize, max_reads: usize, max_execs: usize) -> Vec<String> {
    let without_mutations = trail_lines(trail, 0, max_reads, max_execs);
    let mut left = max_bytes.saturating_sub(without_mutations.iter().map(|line| line_bytes(line)).sum());
    let fitting = trail.count_fitting(&mut left, ToolEffect::is_mutation, |eff| line_bytes(&bullet(eff)));
    trail_lines(trail, fitting, max_reads, max_execs)
}

/// The line and the newline after it.
fn line_bytes(line: &str) -> usize {
    line.len().saturating_add(1)
}

fn bullet(eff: &ToolEffect) -> String {
    match eff {
        ToolEffect::Read { path, status } => format!("- read ({status:?}) {path}"),
        ToolEffect::Edit { path, status } => format!("- edit ({status:?}) {path}"),
        ToolEffect::Create { path, status } => format!("- create ({status:?}) {path}"),
        ToolEffect::Exec { summary, status } => format!("- exec ({status:?}) {summary}"),
    }
}

fn workspace(snapshot: &WorkspaceSnapshot) -> String {
    match snapshot {
        WorkspaceSnapshot::Clean { branch, head } => {
            format!("clean ({} @ {head})", branch.as_deref().unwrap_or("unknown"))
        }
        WorkspaceSnapshot::Dirty {
            branch,
            head,
            changed_paths,
            changed_count,
        } => format!(
            "dirty ({} @ {head}, {} changed: {})",
            branch.as_deref().unwrap_or("unknown"),
            changed_count.unwrap_or(changed_paths.len()),
            changed_paths.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        ),
        WorkspaceSnapshot::Detached { head, dirty } => {
            format!("detached @ {head} (dirty={dirty})")
        }
        WorkspaceSnapshot::OperationInProgress { operation } => format!("git {operation} in progress"),
        WorkspaceSnapshot::NotARepo => "not a git repository".into(),
        WorkspaceSnapshot::Unavailable { reason } => format!("unavailable: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::EffectStatus::{self, Attempted, Confirmed};

    fn create(path: &str, status: EffectStatus) -> ToolEffect {
        ToolEffect::Create {
            path: path.into(),
            status,
        }
    }

    fn edit(path: &str, status: EffectStatus) -> ToolEffect {
        ToolEffect::Edit {
            path: path.into(),
            status,
        }
    }

    fn read(path: &str, status: EffectStatus) -> ToolEffect {
        ToolEffect::Read {
            path: path.into(),
            status,
        }
    }

    fn exec(summary: &str, status: EffectStatus) -> ToolEffect {
        ToolEffect::Exec {
            summary: summary.into(),
            status,
        }
    }

    fn context(workspace: Option<WorkspaceSnapshot>) -> PostCompactContext {
        PostCompactContext {
            trail: ArtifactTrail::fold([
                create("src/new.rs", Attempted),
                edit("src/edit_1.rs", Attempted),
                edit("src/edit_2.rs", Attempted),
                edit("src/edit_3.rs", Attempted),
                edit("src/edit_4.rs", Confirmed),
                read("docs/read_1.md", Attempted),
                read("docs/read_2.md", Attempted),
                read("docs/read_3.md", Confirmed),
                exec("cargo test case_1", Attempted),
                exec("cargo test case_2", Attempted),
                exec("cargo test case_3", Confirmed),
            ]),
            workspace,
        }
    }

    #[test]
    fn the_model_gets_this_message_after_compaction() {
        let nothing_done = PostCompactContext {
            trail: ArtifactTrail::default(),
            workspace: None,
        };
        assert_eq!(
            post_compaction_message(&nothing_done, PolicyLimits::default()),
            "[ctxctl post-compaction state]\n\
             Earlier turns remain searchable in your session archive — use context_search and context_read instead of guessing."
        );

        let workspace = WorkspaceSnapshot::Dirty {
            branch: Some("main".into()),
            head: "abc1234".into(),
            changed_paths: (1..=50).map(|n| format!("{n}.rs")).collect(),
            changed_count: Some(300),
        };
        assert_eq!(
            post_compaction_message(&context(Some(workspace)), PolicyLimits::default()),
            "[ctxctl post-compaction state]\n\
             Session Artifact Trail (tool effects from this session only):\n\
             - create (Attempted) src/new.rs\n\
             - edit (Attempted) src/edit_1.rs\n\
             - edit (Attempted) src/edit_2.rs\n\
             - edit (Attempted) src/edit_3.rs\n\
             - edit (Confirmed) src/edit_4.rs\n\
             - read (Attempted) docs/read_1.md\n\
             - read (Attempted) docs/read_2.md\n\
             - read (Confirmed) docs/read_3.md\n\
             - exec (Attempted) cargo test case_1\n\
             - exec (Attempted) cargo test case_2\n\
             - exec (Confirmed) cargo test case_3\n\
             Workspace Snapshot (shared checkout, not attributed to this session): \
             dirty (main @ abc1234, 300 changed: 1.rs, 2.rs, 3.rs, 4.rs, 5.rs, 6.rs, 7.rs, 8.rs)\n\
             Earlier turns remain searchable in your session archive — use context_search and context_read instead of guessing."
        );
    }

    #[test]
    fn a_message_over_its_limits_counts_what_it_left_out() {
        let limits = PolicyLimits {
            post_compact_max_bytes: 700,
            post_compact_max_reads: 1,
            post_compact_max_execs: 2,
            ..PolicyLimits::default()
        };
        let workspace = WorkspaceSnapshot::Unavailable {
            reason: "git timed out".into(),
        };
        assert_eq!(
            post_compaction_message(&context(Some(workspace)), limits),
            "[ctxctl post-compaction state]\n\
             Session Artifact Trail (tool effects from this session only):\n\
             - edit (Attempted) src/edit_1.rs\n\
             - edit (Attempted) src/edit_2.rs\n\
             - edit (Attempted) src/edit_3.rs\n\
             - edit (Confirmed) src/edit_4.rs\n\
             - (+1 earlier edited/created files in archive)\n\
             - read (Confirmed) docs/read_3.md\n\
             - (+2 earlier read files in archive)\n\
             - exec (Attempted) cargo test case_2\n\
             - exec (Confirmed) cargo test case_3\n\
             - (+1 earlier exec commands in archive)\n\
             Workspace Snapshot (shared checkout, not attributed to this session): unavailable: git timed out\n\
             Earlier turns remain searchable in your session archive — use context_search and context_read instead of guessing."
        );
    }

    #[test]
    fn each_state_of_the_workspace_has_its_own_words() {
        let head = || "abc1234".to_string();
        for (snapshot, words) in [
            (
                WorkspaceSnapshot::Dirty {
                    branch: Some("main".into()),
                    head: head(),
                    changed_paths: vec!["a.rs".into(), "b.rs".into()],
                    changed_count: None,
                },
                "dirty (main @ abc1234, 2 changed: a.rs, b.rs)",
            ),
            (
                WorkspaceSnapshot::Clean {
                    branch: Some("main".into()),
                    head: head(),
                },
                "clean (main @ abc1234)",
            ),
            (
                WorkspaceSnapshot::Clean {
                    branch: None,
                    head: head(),
                },
                "clean (unknown @ abc1234)",
            ),
            (
                WorkspaceSnapshot::Detached {
                    head: head(),
                    dirty: true,
                },
                "detached @ abc1234 (dirty=true)",
            ),
            (
                WorkspaceSnapshot::OperationInProgress {
                    operation: "rebase".into(),
                },
                "git rebase in progress",
            ),
            (WorkspaceSnapshot::NotARepo, "not a git repository"),
        ] {
            assert_eq!(workspace(&snapshot), words);
        }
    }

    #[test]
    fn the_lines_of_a_shortened_trail_count_every_entry_it_left_out() {
        let trail = ArtifactTrail::fold((0..3).flat_map(|i| {
            let path = format!("{i}.rs");
            [
                read(&path, Confirmed),
                edit(&path, Confirmed),
                exec(&format!("run {i}"), Confirmed),
            ]
        }));
        for (mutations, reads, execs) in [
            (3, 3, 3),
            (1, 1, 1),
            (0, 0, 0),
            (1, 3, 3),
            (3, 1, 3),
            (3, 3, 1),
            (1, 0, 0),
            (0, 1, 0),
            (0, 0, 1),
        ] {
            let (bounded, _) = trail.bounded(mutations, reads, execs);
            let left_out = trail.entries.len() - bounded.entries.len();
            let lines = trail_lines(&trail, mutations, reads, execs);
            let notes: Vec<usize> = lines
                .iter()
                .filter_map(|line| line.strip_prefix("- (+")?.split(' ').next()?.parse().ok())
                .collect();
            assert_eq!(lines.len() - notes.len(), bounded.entries.len());
            assert_eq!(notes.iter().sum::<usize>(), left_out, "{lines:#?}");
            assert!(!notes.contains(&0), "{lines:#?}");
        }
    }

    #[test]
    fn a_byte_budget_drops_the_earliest_changes_first() {
        let change = |i: usize| edit(&format!("src/a/much/longer/path/than/the/reads/é{i:03}.rs"), Confirmed);
        let look = |i: usize| read(&format!("{i}.md"), Confirmed);
        let trail = ArtifactTrail::fold((0..100).map(change).chain((0..10).map(look)));
        let all = trail_lines(&trail, usize::MAX, 10, 5);
        let bytes = |lines: &[String]| lines.iter().map(|l| l.len() + 1).sum::<usize>();

        assert_eq!(trail_lines_within(&trail, bytes(&all) + 100, 10, 5), all);

        let budget = 1_000;
        let lines = trail_lines_within(&trail, budget, 10, 5);
        assert!(bytes(&lines) <= budget);
        assert!(lines.contains(&bullet(&change(99))));
        assert!(!lines.contains(&bullet(&change(0))));
        assert!(lines.contains(&bullet(&look(0))));
        assert!(lines.iter().any(|l| l.contains("earlier edited/created files")));
    }
}
