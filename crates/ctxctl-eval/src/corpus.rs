use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use ctxctl_app::{AppConfig, LocalTranscript, local_transcripts};
use ctxctl_domain::{Harness, SessionKey};
use ctxctl_transcript::parse_line;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Split {
    Dev,
    HeldOut,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateSession {
    pub canonical_id: String,
    pub session_key: SessionKey,
    pub harness: Harness,
    pub project_lineage: String,
    pub transcript_path: PathBuf,
    pub compaction_count: usize,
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
pub fn scan_local_corpus(config: &AppConfig, now_unix_secs: u64) -> CorpusManifest {
    let raw_candidates = local_transcripts(config).into_iter().filter_map(candidate);

    // Group by project_lineage and assign alternating groups (sorted by total compactions desc) to dev / held-out.
    let mut by_lineage: BTreeMap<String, Vec<CandidateSession>> = BTreeMap::new();
    for c in raw_candidates {
        by_lineage.entry(c.project_lineage.clone()).or_default().push(c);
    }
    let mut groups: Vec<(String, usize, Vec<CandidateSession>)> = by_lineage
        .into_iter()
        .map(|(lineage, mut list)| {
            list.sort_by(|a, b| {
                b.compaction_count
                    .cmp(&a.compaction_count)
                    .then_with(|| b.total_events.cmp(&a.total_events))
            });
            let total_comp: usize = list.iter().map(|s| s.compaction_count).sum();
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

    CorpusManifest {
        generated_unix_secs: now_unix_secs,
        sessions,
    }
}

/// The session, if it is long enough to replay and compacted at least once.
fn candidate(transcript: LocalTranscript) -> Option<CandidateSession> {
    let LocalTranscript {
        key,
        path,
        claude_project_dir,
    } = transcript;
    let harness = key.harness();
    if harness == Harness::Agy
        || claude_project_dir
            .as_deref()
            .is_some_and(|dir| path.parent() != Some(dir))
    {
        return None;
    }
    let bytes = fs::metadata(&path).ok()?.len();
    if bytes < 8_192 {
        return None;
    }
    let (compaction_count, total_events) = count_compactions(&path, harness)?;
    if compaction_count == 0 {
        return None;
    }
    let project_lineage = match claude_project_dir {
        Some(dir) => normalize_claude_lineage(&dir.file_name()?.to_string_lossy()),
        None => read_codex_cwd(&path).unwrap_or_else(|| "codex-unknown".into()),
    };
    Some(CandidateSession {
        canonical_id: key.canonical_id(),
        session_key: key,
        harness,
        project_lineage,
        transcript_path: path,
        compaction_count,
        total_events,
        bytes,
        split: Split::Dev,
    })
}

fn count_compactions(path: &Path, harness: Harness) -> Option<(usize, usize)> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut compactions = 0usize;
    let mut events = 0usize;
    for line in reader.lines() {
        let Ok(l) = line else {
            continue;
        };
        // Fast string pre-filter for non-compaction bookkeeping lines while still counting real events.
        if let Ok(Some(ev)) = parse_line(harness, &l) {
            events = events.saturating_add(1);
            if ev.is_compaction_boundary {
                compactions = compactions.saturating_add(1);
            }
        }
    }
    Some((compactions, events))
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

fn read_codex_cwd(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let v: serde_json::Value = serde_json::from_str(&first).ok()?;
    let cwd = v.get("payload")?.get("cwd")?.as_str()?;
    Some(normalize_claude_lineage(&cwd.replace('/', "-")))
}

pub fn summarize_manifest(manifest: &CorpusManifest) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for s in &manifest.sessions {
        let split_name = match s.split {
            Split::Dev => "dev",
            Split::HeldOut => "held-out",
        };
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
