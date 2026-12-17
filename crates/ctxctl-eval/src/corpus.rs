use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use ctxctl_app::AppConfig;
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
    let mut raw_candidates = Vec::new();
    scan_claude_projects(&config.claude_config_dir.join("projects"), &mut raw_candidates);
    scan_codex_sessions(&config.codex_home.join("sessions"), &mut raw_candidates);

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
            dev_count += group.len();
            Split::Dev
        } else {
            held_count += group.len();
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

fn scan_claude_projects(root: &Path, out: &mut Vec<CandidateSession>) {
    let Ok(projects) = fs::read_dir(root) else {
        return;
    };
    for proj in projects.flatten() {
        let proj_path = proj.path();
        if !proj_path.is_dir() {
            continue;
        }
        let slug = proj.file_name().to_string_lossy().to_string();
        let lineage = normalize_claude_lineage(&slug);
        let Ok(entries) = fs::read_dir(&proj_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.len() < 8_192 {
                continue;
            }
            if let Some((compactions, total_events)) = count_compactions(&path, Harness::Claude)
                && compactions >= 1
            {
                let sid = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                let key = SessionKey::Claude {
                    session_id: sid,
                    agent_id: None,
                };
                out.push(CandidateSession {
                    canonical_id: key.canonical_id(),
                    session_key: key,
                    harness: Harness::Claude,
                    project_lineage: lineage.clone(),
                    transcript_path: path,
                    compaction_count: compactions,
                    total_events,
                    bytes: meta.len(),
                    split: Split::Dev,
                });
            }
        }
    }
}

fn scan_codex_sessions(root: &Path, out: &mut Vec<CandidateSession>) {
    if !root.exists() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if meta.len() < 8_192 {
                    continue;
                }
                if let Some((compactions, total_events)) = count_compactions(&path, Harness::Codex)
                    && compactions >= 1
                {
                    let tid = extract_uuid_tail(&path).unwrap_or_else(|| {
                        path.file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("unknown")
                            .to_string()
                    });
                    let lineage = read_codex_cwd(&path).unwrap_or_else(|| "codex-unknown".into());
                    let key = SessionKey::Codex { thread_id: tid };
                    out.push(CandidateSession {
                        canonical_id: key.canonical_id(),
                        session_key: key,
                        harness: Harness::Codex,
                        project_lineage: lineage,
                        transcript_path: path,
                        compaction_count: compactions,
                        total_events,
                        bytes: meta.len(),
                        split: Split::Dev,
                    });
                }
            }
        }
    }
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
            events += 1;
            if ev.is_compaction_boundary {
                compactions += 1;
            }
        }
    }
    Some((compactions, events))
}

fn normalize_claude_lineage(slug: &str) -> String {
    // Group worktrees of the same repo together (`-home-user--worktrees-pappardelle-pappardelle-xyz` -> `pappardelle`).
    if let Some(idx) = slug.find("--worktrees-") {
        let rest = &slug[idx + "--worktrees-".len()..];
        if let Some(repo) = rest.split('-').next() {
            return format!("repo:{repo}");
        }
    }
    if let Some(idx) = slug.find("-workspace-") {
        let rest = &slug[idx + "-workspace-".len()..];
        if !rest.is_empty() {
            return format!("repo:{rest}");
        }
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

fn extract_uuid_tail(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() >= 5 {
        let cand = parts[parts.len() - 5..].join("-");
        if cand.len() == 36 {
            return Some(cand);
        }
    }
    None
}

pub fn summarize_manifest(manifest: &CorpusManifest) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for s in &manifest.sessions {
        let split_name = match s.split {
            Split::Dev => "dev",
            Split::HeldOut => "held-out",
        };
        *counts.entry(format!("{split_name}_sessions")).or_insert(0) += 1;
        if s.compaction_count >= 3 {
            *counts.entry(format!("{split_name}_ge3_compactions")).or_insert(0) += 1;
        }
    }
    counts
}
