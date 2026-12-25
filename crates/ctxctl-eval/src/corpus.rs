use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use ctxctl_app::{AppError, CtxApp, InspectRequest, LocalTranscript, PinnedSession, local_transcripts};
use ctxctl_domain::{Harness, InspectDetail, ReadCutoff, SessionKey};
use serde::{Deserialize, Serialize};

use crate::backend::with_causes;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Split {
    Dev,
    HeldOut,
}

impl Split {
    pub const ALL: [Self; 2] = [Self::Dev, Self::HeldOut];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::HeldOut => "held-out",
        }
    }
}

impl FromStr for Split {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let mut all = Self::ALL.into_iter();
        all.find(|split| split.as_str() == name)
            .ok_or_else(|| format!("unknown split `{name}`"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateSession {
    pub canonical_id: String,
    pub session_key: SessionKey,
    pub harness: Harness,
    pub project_lineage: String,
    pub transcript_path: PathBuf,
    pub compaction_count: u32,
    pub total_events: usize,
    pub bytes: u64,
    pub split: Split,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CorpusManifest {
    pub generated_unix_secs: u64,
    pub sessions: Vec<CandidateSession>,
}

/// Scan local Claude Code and Codex session transcripts for multi-compaction candidates,
/// assigning splits strictly by project lineage so dev and held-out never share a repo.
///
/// `scratch` is an app whose archives nobody else needs: the scan indexes every session, and purges each
/// once it is counted.
pub fn scan_local_corpus(scratch: &CtxApp, now_unix_secs: u64) -> Result<CorpusManifest, String> {
    // Group by project_lineage and assign alternating groups (sorted by total compactions desc) to dev / held-out.
    let mut by_lineage: BTreeMap<String, Vec<CandidateSession>> = BTreeMap::new();
    for transcript in local_transcripts(scratch.config()) {
        if let Some(c) = candidate(scratch, transcript)? {
            by_lineage.entry(c.project_lineage.clone()).or_default().push(c);
        }
    }
    let mut groups: Vec<(String, u32, Vec<CandidateSession>)> = by_lineage
        .into_iter()
        .map(|(lineage, mut list)| {
            list.sort_by(|a, b| {
                b.compaction_count
                    .cmp(&a.compaction_count)
                    .then_with(|| b.total_events.cmp(&a.total_events))
            });
            let total_comp: u32 = list.iter().map(|s| s.compaction_count).sum();
            (lineage, total_comp, list)
        })
        .collect();
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut sessions = Vec::new();
    let mut dev_count = 0usize;
    let mut held_count = 0usize;
    for (_, _, mut group) in groups {
        let split = if dev_count <= held_count {
            dev_count = dev_count.saturating_add(group.len());
            Split::Dev
        } else {
            held_count = held_count.saturating_add(group.len());
            Split::HeldOut
        };
        for item in &mut group {
            item.split = split;
        }
        sessions.extend(group);
    }

    Ok(CorpusManifest {
        generated_unix_secs: now_unix_secs,
        sessions,
    })
}

/// The session, if it is long enough to replay and compacted at least once.
fn candidate(scratch: &CtxApp, transcript: LocalTranscript) -> Result<Option<CandidateSession>, String> {
    let harness = transcript.key.harness();
    let project_dir = transcript.claude_project_dir.as_deref();
    if harness == Harness::Agy || project_dir.is_some_and(|dir| transcript.path.parent() != Some(dir)) {
        return Ok(None);
    }
    let Some(bytes) = fs::metadata(&transcript.path).ok().map(|meta| meta.len()) else {
        return Ok(None);
    };
    if bytes < 8_192 {
        return Ok(None);
    }
    let Some((compaction_count, total_events)) = count_events(scratch, &transcript)? else {
        return Ok(None);
    };
    if compaction_count == 0 {
        return Ok(None);
    }
    let project_lineage = match project_dir {
        Some(dir) => normalize_claude_lineage(&dir.file_name().unwrap_or_default().to_string_lossy()),
        None => transcript.codex_cwd().map_or_else(
            || "codex-unknown".into(),
            |cwd| normalize_claude_lineage(&cwd.as_str().replace('/', "-")),
        ),
    };
    Ok(Some(CandidateSession {
        canonical_id: transcript.key.canonical_id(),
        session_key: transcript.key,
        harness,
        project_lineage,
        transcript_path: transcript.path,
        compaction_count,
        total_events,
        bytes,
        split: Split::Dev,
    }))
}

/// How many compactions and events a session has, or `None` if its transcript has just gone.
fn count_events(scratch: &CtxApp, transcript: &LocalTranscript) -> Result<Option<(u32, usize)>, String> {
    let id = transcript.key.canonical_id();
    let explain = |err: AppError| format!("{id}: {}", with_causes(&err));
    let session = PinnedSession {
        key: transcript.key.clone(),
        transcript_path: transcript.path.clone(),
        cutoff: ReadCutoff::Live,
        reader: None,
    };
    let request = InspectRequest {
        detail: InspectDetail::Summary,
        limit: None,
    };
    let counted = match scratch.inspect(session.bind(), request) {
        Ok(result) => Some((result.compaction_generation.0, result.total_events)),
        Err(AppError::TranscriptNotFound(_)) => None,
        Err(err) => return Err(explain(err)),
    };
    scratch.purge_session(&id).map_err(explain)?;
    Ok(counted)
}

fn normalize_claude_lineage(slug: &str) -> String {
    // Group worktrees of the same repo together (`-home-user--worktrees-pappardelle-pappardelle-xyz` -> `pappardelle`).
    if let Some((_, rest)) = slug.split_once("--worktrees-")
        && let Some(repo) = rest.split('-').next()
    {
        return format!("repo:{repo}");
    }
    if let Some((_, repo)) = slug.split_once("-workspace-")
        && !repo.is_empty()
    {
        return format!("repo:{repo}");
    }
    slug.to_string()
}

pub fn summarize_manifest(manifest: &CorpusManifest) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for s in &manifest.sessions {
        let split_name = s.split.as_str();
        let mut add_one = |label: &str| {
            let count: &mut usize = counts.entry(format!("{split_name}_{label}")).or_default();
            *count = count.saturating_add(1);
        };
        add_one("sessions");
        if s.compaction_count >= 3 {
            add_one("ge3_compactions");
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use ctxctl_app::{AppConfig, SystemClock};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;

    /// Over the length below which a session is left out, with this many compactions.
    fn session(first_row: &Value, compaction: &Value, compactions: usize) -> String {
        let filler = json!({"type": "unknown", "text": "x".repeat(8_192)});
        let mut rows = vec![first_row, &filler];
        rows.extend(std::iter::repeat_n(compaction, compactions));
        rows.iter().map(|row| format!("{row}\n")).collect()
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_split_has_one_name_in_files_and_on_the_command_line() {
        for split in Split::ALL {
            assert_eq!(json!(split), split.as_str());
            assert_eq!(split.as_str().parse(), Ok(split));
        }
    }

    #[test]
    fn a_scan_lists_each_compacted_session_under_its_project_and_splits_by_project() {
        let tmp = TempDir::new().unwrap();
        let prompt = json!({"type": "user", "origin": {"kind": "human"}, "message": {"role": "user", "content": "hi"}});
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "content": "Conversation compacted"});
        let claude = |compactions| session(&prompt, &boundary, compactions);
        let projects = tmp.path().join("claude/projects");
        for (path, text) in [
            ("-home-u-workspace-app/main.jsonl", claude(2)),
            ("-home-u--worktrees-app-fix/worktree.jsonl", claude(1)),
            ("-home-u-workspace-app/uncompacted.jsonl", claude(0)),
            ("-home-u-workspace-app/short.jsonl", format!("{prompt}\n{boundary}\n")),
            ("-home-u-workspace-app/main/subagents/agent-a1.jsonl", claude(1)),
        ] {
            write(&projects.join(path), &text);
        }
        let compacted = json!({"type": "compacted", "payload": {"message": "summary"}});
        let meta = |cwd: &str| json!({"type": "session_meta", "payload": {"cwd": cwd}});
        for (n, first_row) in [
            (1, meta("/home/u/workspace/app")),
            (2, meta("/srv/tool")),
            (3, json!({})),
        ] {
            let name = format!("rollout-2026-12-16T10-00-00-01a2a64c-000{n}-7a93-a801-77a3e15cebac.jsonl");
            let rollout = tmp.path().join("codex/sessions/2026/12/16").join(name);
            write(&rollout, &session(&first_row, &compacted, 1));
        }

        let config = AppConfig::rooted_at(tmp.path());
        let archives = config.state_dir.join("sessions");
        let app = CtxApp::open(config, Arc::new(SystemClock)).unwrap();
        let manifest = scan_local_corpus(&app, 0).unwrap();
        let mut listed: Vec<_> = manifest
            .sessions
            .iter()
            .map(|s| {
                let id = s.canonical_id.as_str();
                (
                    s.project_lineage.as_str(),
                    id,
                    s.compaction_count,
                    s.total_events,
                    s.split,
                )
            })
            .collect();
        listed.sort_by_key(|(lineage, id, ..)| (*lineage, *id));
        let codex = |n| format!("codex:01a2a64c-000{n}-7a93-a801-77a3e15cebac");
        assert_eq!(
            listed,
            [
                ("-srv-tool", codex(2).as_str(), 1, 1, Split::HeldOut),
                ("codex-unknown", &codex(3), 1, 1, Split::HeldOut),
                ("repo:app", "claude:main", 2, 3, Split::Dev),
                ("repo:app", "claude:worktree", 1, 2, Split::Dev),
                ("repo:app", &codex(1), 1, 1, Split::Dev),
            ]
        );
        assert_eq!(fs::read_dir(archives).unwrap().count(), 0, "a session wasn't purged");
    }
}
