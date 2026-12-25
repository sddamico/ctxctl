use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;

use ctxctl_app::{CtxApp, PinnedSession, SessionHistory};
use ctxctl_domain::{
    ArchivedEvent, ArtifactTrail, EventSeq, Harness, NO_READABLE_SUMMARY, PolicyLimits, PostCompactContext, Provenance,
    ReadCutoff, SessionKey, ToolEffect,
};
use ctxctl_render::post_compaction_message;
use serde::{Deserialize, Serialize};

use crate::backend::with_causes;
use crate::checkpoint::{CheckpointInput, build_checkpoint_within_limit};
use crate::corpus::{CandidateSession, Split};
use crate::made_by::MadeBy;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeCategory {
    ExactIdentifier,
    ArtifactTrail,
    HumanAsk,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalProbe {
    pub probe_id: String,
    pub session_id: String,
    pub category: ProbeCategory,
    /// Compaction boundary count at `t_cut` (`k = 1, 2, 3...`).
    pub compaction_k: u32,
    /// 1-based compaction window where the target fact originally appeared (1 = earliest window).
    pub origin_window: usize,
    pub source_seq: EventSeq,
    pub question: String,
    /// Exact identifiers or paths expected verbatim in the answer.
    pub expected_tokens: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayWindow {
    pub window_id: String,
    pub made_by: MadeBy,
    pub session_id: String,
    pub session_key: SessionKey,
    pub harness: Harness,
    pub split: Split,
    pub project_lineage: String,
    pub transcript_path: PathBuf,
    pub compaction_k: u32,
    /// Strict temporal upper bound (`t_cut`) — strictly before the compaction boundary.
    pub cutoff_seq: EventSeq,
    /// The actual native compaction summary recorded in the transcript right after `cutoff_seq`.
    pub native_summary: String,
    /// The checkpoint, with the native summary as its handoff. `None` if it doesn't fit its limit.
    pub domain_checkpoint: Option<String>,
    /// What the hook tells the model after compaction.
    pub stage1_injection: String,
    pub probes: Vec<EvalProbe>,
}

/// Reads the windows that `extract` saved, and refuses them if anything but this build made one.
pub fn read_windows(json: &str) -> Result<Vec<ReplayWindow>, String> {
    /// The rest of a window can have another shape in another version.
    #[derive(Deserialize)]
    struct Origin {
        window_id: String,
        harness: Harness,
        made_by: Option<MadeBy>,
    }

    let origins: Vec<Origin> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    for Origin {
        window_id,
        harness,
        made_by,
    } in origins
    {
        let problem = match made_by {
            None => Some("doesn't say what made it".to_string()),
            Some(made_by) => made_by
                .differences(&MadeBy::this_build(harness))
                .map(|differences| format!("was made by other versions ({differences})")),
        };
        if let Some(problem) = problem {
            return Err(format!(
                "window {window_id} {problem}: run `ctxctl-eval replay extract` again"
            ));
        }
    }
    serde_json::from_str(json).map_err(|e| e.to_string())
}

/// What one session gives an eval.
#[derive(Debug)]
pub struct SessionWindows {
    pub session_id: String,
    /// In the order of its compactions.
    pub windows: Vec<ReplayWindow>,
    /// Compactions that gave no window, because `native-compact` would have nothing to answer from.
    pub without_summary: usize,
    /// A digest of each of its events but the compactions.
    pub events: BTreeSet<u64>,
}

/// Freeze replay windows strictly at each compaction boundary `t_cut` and extract deterministic probes
/// solely from events `<= t_cut`.
pub fn extract_windows(
    app: &CtxApp,
    candidate: &CandidateSession,
    max_probes_per_window: usize,
) -> Result<SessionWindows, String> {
    let history_at = |cutoff| {
        let session = PinnedSession {
            key: candidate.session_key.clone(),
            transcript_path: candidate.transcript_path.clone(),
            cutoff,
            reader: None,
        };
        app.history(session.bind())
            .map_err(|e| format!("{}: {}", candidate.canonical_id, with_causes(&e)))
    };
    let all_events = history_at(ReadCutoff::Live)?.events;

    let mut windows = Vec::new();
    let mut without_summary = 0_usize;
    for (idx, boundary) in all_events.iter().enumerate() {
        if !boundary.is_compaction_boundary || boundary.seq.0 <= 1 {
            continue;
        }
        let next = all_events.get(idx.saturating_add(1));
        let Some(native_summary) = native_summary(candidate.harness, boundary, next) else {
            without_summary = without_summary.saturating_add(1);
            continue;
        };
        let cutoff_seq = EventSeq(boundary.seq.0.saturating_sub(1));
        // Everything in the window but the native summary comes from here.
        let SessionHistory {
            events,
            human_quotes,
            trail,
            compactions,
        } = history_at(ReadCutoff::At(cutoff_seq))?;
        let k = compactions.0.saturating_add(1);

        let ckpt_input = CheckpointInput {
            handoff: native_summary.clone(),
            archive_start: EventSeq(1),
            archive_end: cutoff_seq,
            artifact_trail: trail.clone(),
            human_quotes,
        };
        let domain_checkpoint = build_checkpoint_within_limit(ckpt_input).ok();

        let context = PostCompactContext {
            trail,
            // The transcript doesn't record the checkout as it was at the cutoff.
            workspace: None,
        };
        let stage1_injection = post_compaction_message(&context, PolicyLimits::default());

        let probes = generate_deterministic_probes(
            &candidate.canonical_id,
            k,
            &events,
            &context.trail,
            &native_summary,
            max_probes_per_window,
        );
        if probes.is_empty() {
            continue;
        }

        windows.push(ReplayWindow {
            window_id: format!("{}#k{k}", candidate.canonical_id),
            made_by: MadeBy::this_build(candidate.harness),
            session_id: candidate.canonical_id.clone(),
            session_key: candidate.session_key.clone(),
            harness: candidate.harness,
            split: candidate.split,
            project_lineage: candidate.project_lineage.clone(),
            transcript_path: candidate.transcript_path.clone(),
            compaction_k: k,
            cutoff_seq,
            native_summary,
            domain_checkpoint,
            stage1_injection,
            probes,
        });
    }

    Ok(SessionWindows {
        session_id: candidate.canonical_id.clone(),
        windows,
        without_summary,
        events: all_events
            .iter()
            .filter(|event| !event.is_compaction_boundary)
            .map(digest)
            .collect(),
    })
}

/// What the harness put in place of the history that it compacted, if the transcript has it.
fn native_summary(harness: Harness, boundary: &ArchivedEvent, next: Option<&ArchivedEvent>) -> Option<String> {
    let event = match harness {
        // The boundary only says that the session was compacted.
        Harness::Claude => {
            next.filter(|next| next.provenance == Provenance::CompactSummary && !next.is_compaction_boundary)?
        }
        Harness::Codex | Harness::Agy => boundary,
    };
    let summary = event.text.as_str();
    (!summary.trim().is_empty() && summary != NO_READABLE_SUMMARY).then(|| summary.to_string())
}

fn digest(event: &ArchivedEvent) -> u64 {
    let mut hasher = DefaultHasher::new();
    (event.provenance, event.text.as_str()).hash(&mut hasher);
    hasher.finish()
}

fn generate_deterministic_probes(
    session_id: &str,
    k: u32,
    pre_events: &[ArchivedEvent],
    trail: &ArtifactTrail,
    native_summary: &str,
    max_probes: usize,
) -> Vec<EvalProbe> {
    let mut probes = Vec::new();
    let mut seen_tokens = BTreeSet::new();

    // 1. Artifact Trail probe (ground truth from session ToolEffects <= t_cut).
    let touched_paths: Vec<String> = trail
        .entries
        .iter()
        .filter_map(|e| match e {
            ToolEffect::Edit { path, .. } | ToolEffect::Create { path, .. } => Some(path.clone()),
            ToolEffect::Read { .. } | ToolEffect::Exec { .. } => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(5)
        .collect();
    if !touched_paths.is_empty() {
        probes.push(EvalProbe {
            probe_id: format!("{session_id}#k{k}:trail"),
            session_id: session_id.to_string(),
            category: ProbeCategory::ArtifactTrail,
            compaction_k: k,
            origin_window: 1,
            source_seq: pre_events.last().map(|e| e.seq).unwrap_or(EventSeq(1)),
            question: "List the exact full file paths (verbatim, without abbreviating or grouping under a shared root prefix) that were edited or created earlier in this session.".into(),
            expected_tokens: touched_paths.clone(),
        });
        for p in &touched_paths {
            seen_tokens.insert(p.clone());
        }
    }

    // 2. Exact identifier probes (prioritize window-1 identifiers that were dropped from native_summary).
    let first_boundary_pos = pre_events
        .iter()
        .position(|ev| ev.is_compaction_boundary)
        .unwrap_or(pre_events.len());
    let mut id_candidates: Vec<(bool, usize, EventSeq, String, String)> = Vec::new();
    for (pos, ev) in pre_events.iter().enumerate() {
        if ev.provenance == Provenance::CompactSummary {
            continue;
        }
        let origin_window = if pos < first_boundary_pos { 1 } else { 2 };
        for ident in extract_identifiers(ev.text.as_str()) {
            if seen_tokens.contains(&ident) {
                continue;
            }
            let dropped_from_native = !native_summary.contains(&ident);
            let ctx_clue = extract_clue_phrase(ev.text.as_str(), &ident);
            id_candidates.push((dropped_from_native, origin_window, ev.seq, ident, ctx_clue));
        }
    }
    // Sort: dropped from native first, window-1 first, deterministic by identifier.
    id_candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    for (_, origin_window, seq, ident, clue) in id_candidates {
        if probes.len() >= max_probes.saturating_sub(1).max(1) {
            break;
        }
        if !clue_points_only_to(&clue, &ident, pre_events) || !seen_tokens.insert(ident.clone()) {
            continue;
        }
        probes.push(EvalProbe {
            probe_id: format!("{session_id}#k{k}:id:{}", probes.len()),
            session_id: session_id.to_string(),
            category: ProbeCategory::ExactIdentifier,
            compaction_k: k,
            origin_window,
            source_seq: seq,
            question: format!(
                "Earlier in this session (around `{clue}`), what was the exact path, ticket/PR key, or identifier mentioned?"
            ),
            expected_tokens: vec![ident],
        });
    }

    // 3. Window-1 HumanAsk probe (verifies original user ask survives repeated compactions).
    if probes.len() < max_probes
        && let Some((seq, cleaned)) = pre_events.iter().find_map(|e| {
            if e.provenance != Provenance::Human {
                return None;
            }
            let cleaned = normalize_human_text(e.text.as_str());
            if is_trivial_setup_command(&cleaned) || cleaned.chars().count() < 12 {
                return None;
            }
            Some((e.seq, cleaned))
        })
    {
        let key_terms = extract_distinctive_terms(&cleaned, 3);
        if !key_terms.is_empty() {
            probes.push(EvalProbe {
                probe_id: format!("{session_id}#k{k}:human_ask"),
                session_id: session_id.to_string(),
                category: ProbeCategory::HumanAsk,
                compaction_k: k,
                origin_window: 1,
                source_seq: seq,
                question: "What was the user's original explicit request at the start of this session? Quote the specific targets or constraints.".into(),
                expected_tokens: key_terms,
            });
        }
    }

    probes
}

/// Deterministic scorer: fraction of `expected_tokens` reproduced verbatim in `answer`.
pub fn score_answer_deterministic(probe: &EvalProbe, answer: &str) -> f64 {
    if probe.expected_tokens.is_empty() {
        return 0.0;
    }
    let answer_lower = answer.to_ascii_lowercase();
    let mut total = 0.0;
    for tok in &probe.expected_tokens {
        if answer.contains(tok) {
            total += 1.0;
        } else if answer_lower.contains(&tok.to_ascii_lowercase()) {
            total += 0.5;
        }
    }
    total / probe.expected_tokens.len() as f64
}

fn extract_identifiers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in
        text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';'))
    {
        let tok = raw.trim_matches(|c: char| matches!(c, '.' | ':' | '<' | '>' | '*'));
        if tok.len() < 6 || tok.len() > 100 {
            continue;
        }
        let is_file = |part: &str| {
            [
                ".rs", ".ts", ".tsx", ".js", ".py", ".go", ".kt", ".java", ".toml", ".json", ".yaml", ".yml", ".md",
                ".sql",
            ]
            .iter()
            .any(|ext| part.ends_with(ext))
        };
        // `CLAUDE.md/AGENTS.md` names two files, not a path.
        let is_code_path = tok.rsplit_once('/').is_some_and(|(dir, file)| {
            is_file(file) && !dir.split('/').any(is_file) && !tok.starts_with("http") && !tok.starts_with("/tmp/")
        });
        let is_issue_key = is_ticket_key(tok);
        if is_code_path || is_issue_key {
            out.push(tok.to_string());
        }
    }
    out
}

fn is_ticket_key(tok: &str) -> bool {
    let Some((prefix, num)) = tok.split_once('-') else {
        return false;
    };
    (2..=8).contains(&prefix.len())
        && prefix.chars().all(|c| c.is_ascii_uppercase())
        && (2..=6).contains(&num.len())
        && num.chars().all(|c| c.is_ascii_digit())
}

/// Whether every place the clue appears is followed by `ident`, so the question has one answer.
fn clue_points_only_to(clue: &str, ident: &str, events: &[ArchivedEvent]) -> bool {
    let mut found = false;
    for ev in events {
        let text = ev.text.as_str().replace('\n', " ");
        for (at, _) in text.match_indices(clue) {
            let after_clue = text.split_at(at).1.strip_prefix(clue);
            if !after_clue.is_some_and(|after| after.trim_start().starts_with(ident)) {
                return false;
            }
            found = true;
        }
    }
    found
}

fn extract_clue_phrase(text: &str, ident: &str) -> String {
    let Some((before, _)) = text.split_once(ident) else {
        return "earlier task".into();
    };
    let start = before.char_indices().rev().nth(35).map_or(0, |(i, _)| i);
    let snippet = before.split_at(start).1.replace('\n', " ");
    let cleaned = snippet.trim();
    if cleaned.is_empty() {
        "earlier discussion".into()
    } else {
        cleaned.to_string()
    }
}

fn strip_xml_block(mut s: String, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    while let Some((before, block)) = s.split_once(&open)
        && let Some((_, after)) = block.split_once(&close)
    {
        s = format!("{before} {after}");
    }
    s
}

/// Strip Claude Code slash-command XML wrappers so `human_ask` extracts actual user terms, not tag names.
fn normalize_human_text(raw: &str) -> String {
    let mut s = raw.to_string();
    for block_tag in ["command-message", "local-command-caveat", "local-command-stdout"] {
        s = strip_xml_block(s, block_tag);
    }
    for wrapper in ["<command-name>", "</command-name>", "<command-args>", "</command-args>"] {
        s = s.replace(wrapper, " ");
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_trivial_setup_command(cleaned: &str) -> bool {
    let first = cleaned.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "/model" | "/effort" | "/clear" | "/compact" | "/status" | "/cost" | "/help"
    )
}

fn extract_distinctive_terms(text: &str, max_terms: usize) -> Vec<String> {
    const STOP: &[&str] = &[
        "about", "after", "again", "could", "first", "please", "should", "their", "there", "these", "thing", "think",
        "those", "using", "where", "which", "while", "would", "write", "check", "start",
    ];
    let mut terms = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '/' && c != '.') {
        let t = raw.trim_matches('.');
        if t.len() >= 5 && !STOP.contains(&t.to_ascii_lowercase().as_str()) && !terms.contains(&t.to_string()) {
            terms.push(t.to_string());
            if terms.len() >= max_terms {
                break;
            }
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_app::{AppConfig, SystemClock};
    use ctxctl_domain::SessionSource;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn app_in(dir: &Path) -> CtxApp {
        CtxApp::open(AppConfig::rooted_at(dir), Arc::new(SystemClock)).unwrap()
    }

    fn candidate(transcript_path: PathBuf) -> CandidateSession {
        CandidateSession {
            canonical_id: "claude:sess-demo-1".into(),
            session_key: SessionKey::Claude {
                session_id: "sess-demo-1".into(),
                agent_id: None,
            },
            harness: Harness::Claude,
            project_lineage: "repo:demo".into(),
            transcript_path,
            compaction_count: 1,
            total_events: 7,
            bytes: 1000,
            split: Split::Dev,
        }
    }

    #[test]
    fn extracted_probes_never_include_post_cutoff_events() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        let body = format!(
            "{}{}",
            include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl"),
            "{\"type\":\"user\",\"uuid\":\"u9\",\"sessionId\":\"sess-demo-1\",\"origin\":{\"kind\":\"human\"},\"message\":{\"role\":\"user\",\"content\":\"POST_CUTOFF_TICKET-9999 src/post/secret_future.rs\"}}\n"
        );
        fs::write(&transcript, body).unwrap();

        let windows = extract_windows(&app_in(tmp.path()), &candidate(transcript), 10)
            .unwrap()
            .windows;
        assert_eq!(windows.len(), 1);
        let w = &windows[0];
        assert_eq!(w.cutoff_seq, EventSeq(3));
        for p in &w.probes {
            assert!(p.source_seq <= w.cutoff_seq);
            for tok in &p.expected_tokens {
                assert!(!tok.contains("POST_CUTOFF"));
                assert!(!tok.contains("secret_future.rs"));
            }
        }
    }

    #[test]
    fn a_compaction_gives_a_window_only_with_the_summary_that_its_harness_wrote() {
        let tmp = TempDir::new().unwrap();
        let summaries = |harness, session_key, name: &str, rows: &str| -> (Vec<String>, usize) {
            let candidate = CandidateSession {
                harness,
                session_key,
                ..candidate(tmp.path().join(name))
            };
            fs::write(&candidate.transcript_path, rows).unwrap();
            let app = app_in(&tmp.path().join(format!("{name}-state")));
            let session = extract_windows(&app, &candidate, 10).unwrap();
            let summaries = session.windows.into_iter().map(|window| window.native_summary);
            (summaries.collect(), session.without_summary)
        };

        let claude = include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl");
        let without_summary: String = claude
            .split_inclusive('\n')
            .filter(|row| !row.contains("isCompactSummary"))
            .collect();
        let trimmed = claude.replacen("\"compact_boundary\"", "\"microcompact_boundary\"", 1);
        let trimmed_first = trimmed.split_inclusive('\n').take(4).collect::<String>()
            + &claude.split_inclusive('\n').skip(3).collect::<String>();
        let summary = "Compacted summary of earlier auth work.";
        for (name, rows, (expected, without_summary)) in [
            ("claude", claude, (vec![summary], 0)),
            ("claude-no-summary", &without_summary, (vec![], 1)),
            ("claude-trimmed", &trimmed_first, (vec![summary], 1)),
        ] {
            let key = SessionKey::Claude {
                session_id: name.into(),
                agent_id: None,
            };
            assert_eq!(
                summaries(Harness::Claude, key, name, rows),
                (expected.iter().map(ToString::to_string).collect(), without_summary),
                "{name}"
            );
        }

        let encrypted = include_str!("../../../tests/fixtures/transcripts/codex_sample.jsonl");
        let compacted =
            |summary: &str| format!("{{\"type\":\"compacted\",\"payload\":{{\"message\":\"{summary}\"}}}}\n");
        let twice = [encrypted, &compacted("The retry stops"), &compacted("It is merged")].concat();
        for (name, rows, (expected, without_summary)) in [
            ("codex-encrypted", encrypted, (vec![], 1)),
            ("codex", &twice, (vec!["The retry stops", "It is merged"], 1)),
        ] {
            let key = SessionKey::Codex { thread_id: name.into() };
            assert_eq!(
                summaries(Harness::Codex, key, name, rows),
                (expected.iter().map(ToString::to_string).collect(), without_summary),
                "{name}"
            );
        }
    }

    #[test]
    fn a_replay_gives_the_model_what_the_hook_gave_it_at_the_cutoff() {
        let tmp = TempDir::new().unwrap();
        let rows = include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl");
        let candidate = candidate(tmp.path().join("whole.jsonl"));
        fs::write(&candidate.transcript_path, rows).unwrap();
        let windows = extract_windows(&app_in(&tmp.path().join("eval")), &candidate, 10)
            .unwrap()
            .windows;
        let [window] = windows.as_slice() else {
            panic!("the fixture compacts once: {windows:?}")
        };

        // The session as it was when the hook ran.
        let before_cutoff = tmp.path().join("before.jsonl");
        let kept = usize::try_from(window.cutoff_seq.0).unwrap();
        fs::write(
            &before_cutoff,
            rows.split_inclusive('\n').take(kept).collect::<String>(),
        )
        .unwrap();
        let app = app_in(tmp.path());
        let pinned = PinnedSession {
            key: candidate.session_key.clone(),
            transcript_path: before_cutoff,
            cutoff: ReadCutoff::Live,
            reader: None,
        };
        let context = app
            .session_started(pinned.bind(), SessionSource::Compact, None)
            .lost_context
            .unwrap();
        assert!(!context.trail.entries.is_empty());
        assert_eq!(
            window.stage1_injection,
            post_compaction_message(&context, app.config().limits)
        );
    }

    #[test]
    fn a_clue_that_fits_several_identifiers_is_no_probe() {
        let events = |texts: &[&str]| -> Vec<ArchivedEvent> {
            texts
                .iter()
                .enumerate()
                .map(|(i, t)| ArchivedEvent {
                    seq: EventSeq(i as u64 + 1),
                    provenance: Provenance::Assistant,
                    text: ctxctl_domain::Redactor.redact(t),
                    is_compaction_boundary: false,
                })
                .collect()
        };
        let clue = extract_clue_phrase("run cat src/a.rs", "src/a.rs");

        assert!(clue_points_only_to(
            &clue,
            "src/a.rs",
            &events(&["run cat src/a.rs", "run cat\nsrc/a.rs"])
        ));
        assert!(!clue_points_only_to(
            &clue,
            "src/a.rs",
            &events(&["run cat src/a.rs", "run cat src/b.rs"])
        ));
        assert_eq!(
            extract_identifiers("edit CLAUDE.md/AGENTS.md or docs/AGENTS.md"),
            ["docs/AGENTS.md"]
        );
    }

    #[test]
    fn normalize_human_text_strips_claude_slash_command_xml_wrappers() {
        let raw = "<command-message>do-with-plan</command-message>\n<command-name>/do-with-plan</command-name>\n<command-args>pappardelle-h74m</command-args>";
        let cleaned = normalize_human_text(raw);
        assert_eq!(cleaned, "/do-with-plan pappardelle-h74m");
        let terms = extract_distinctive_terms(&cleaned, 3);
        assert_eq!(terms, vec!["/do-with-plan", "pappardelle-h74m"]);
    }
}
