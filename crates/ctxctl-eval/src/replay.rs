//! What each `replay` command does. The arguments and the printing are left to `main`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;

use ctxctl_app::{AppConfig, SystemClock};
use ctxctl_domain::{Clock, Harness};
use serde::Serialize;
use tempfile::TempDir;

use crate::backend::open_app;
use crate::corpus::{CorpusManifest, Split, scan_local_corpus};
use crate::gates::EvalGates;
use crate::made_by::MadeBy;
use crate::probe_set::{LeftOut, ProbeSet, RelatedSessions};
use crate::probes::{EvalProbe, ReplayWindow, extract_windows, read_windows};
use crate::runner::{
    EvalArm, EvalRun, EvalRunReport, ProbeRunRecord, aggregate_report, check_ctxctl, default_ctxctl_bin, execute_probe,
};

/// Where the manifest, the windows, their archives and the results are. They hold private transcripts, so
/// it is outside git.
pub struct CorpusDir(PathBuf);

impl CorpusDir {
    pub fn at(dir: PathBuf) -> Self {
        Self(dir)
    }

    pub fn of(config: &AppConfig) -> Self {
        Self(config.state_dir.join("eval-corpus"))
    }

    fn manifest(&self) -> PathBuf {
        self.0.join("manifest.json")
    }

    fn windows(&self, split: Split) -> PathBuf {
        self.0.join(format!("windows-{}.json", split.as_str()))
    }

    fn archives(&self) -> PathBuf {
        self.0.join("archive-state")
    }

    fn results(&self, split: Split, harness: Harness) -> PathBuf {
        let split = split.as_str();
        self.0.join(match harness {
            Harness::Claude => format!("results-{split}.json"),
            Harness::Codex | Harness::Agy => format!("results-{split}-{}.json", harness.as_str()),
        })
    }
}

/// What a command made, and the file it is in.
#[derive(Debug)]
pub struct Saved<T> {
    pub content: T,
    pub path: PathBuf,
}

fn save<T: Serialize>(content: T, path: PathBuf) -> Result<Saved<T>, String> {
    let json = serde_json::to_string_pretty(&content).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Saved { content, path })
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn scan(config: &AppConfig, corpus: &CorpusDir) -> Result<Saved<CorpusManifest>, String> {
    fs::create_dir_all(&corpus.0).map_err(|e| format!("{}: {e}", corpus.0.display()))?;
    // Beside the corpus, because a session's archive can be too large for a `/tmp` in memory.
    let scratch = TempDir::new_in(&corpus.0).map_err(|e| e.to_string())?;
    let app = open_app(config, scratch.path().into())?;
    save(scan_local_corpus(&app, SystemClock.now_unix_secs())?, corpus.manifest())
}

pub struct ExtractRequest {
    pub split: Split,
    pub max_windows: usize,
    pub max_per_session: usize,
    pub max_probes_per_window: usize,
}

/// The windows that an extraction saved, and what to know about them before a run.
#[derive(Debug)]
pub struct Extraction {
    pub windows: Saved<Vec<ReplayWindow>>,
    pub left_out: LeftOut,
    pub related_sessions: Vec<RelatedSessions>,
}

pub fn extract(config: &AppConfig, corpus: &CorpusDir, request: &ExtractRequest) -> Result<Extraction, String> {
    let manifest: CorpusManifest = serde_json::from_str(&read(&corpus.manifest())?).map_err(|e| e.to_string())?;
    let app = open_app(config, corpus.archives())?;

    let mut set = ProbeSet::default();
    for candidate in manifest.sessions.iter().filter(|s| s.split == request.split) {
        let room = request.max_windows.saturating_sub(set.windows.len());
        if room == 0 {
            break;
        }
        // Few windows of each session, so that the cluster bootstrap spans distinct sessions.
        let kept = request.max_per_session.max(1).min(room);
        set.add(extract_windows(&app, candidate, request.max_probes_per_window)?, kept);
    }
    Ok(Extraction {
        left_out: set.left_out,
        related_sessions: set.related_sessions(),
        windows: save(set.windows, corpus.windows(request.split))?,
    })
}

pub struct RunRequest {
    pub split: Split,
    pub harness: Harness,
    pub model: Option<String>,
    pub max_probes: usize,
    pub concurrency: usize,
    pub ctxctl_bin: Option<PathBuf>,
    pub output: Option<PathBuf>,
}

/// One probe in one arm.
#[derive(Clone, Copy)]
pub struct Job<'a> {
    /// Counts from 1. All of a probe's arms have the same.
    pub probe_number: usize,
    pub window: &'a ReplayWindow,
    pub probe: &'a EvalProbe,
    pub arm: EvalArm,
}

/// What `run` is doing, from any of its threads.
pub enum Progress<'a> {
    Started {
        job: Job<'a>,
        harness: Harness,
        /// How many the run has.
        probes: usize,
    },
    Finished(&'a ProbeRunRecord),
}

/// Asks the harness every chosen probe in every arm.
pub fn run(
    corpus: &CorpusDir,
    request: RunRequest,
    progress: impl Fn(Progress<'_>) + Sync,
) -> Result<Saved<EvalRunReport>, String> {
    let harness = request.harness;
    let model = request.model.unwrap_or_else(|| default_model_for(harness).to_string());
    let ctxctl_bin = request.ctxctl_bin.unwrap_or_else(default_ctxctl_bin);
    let windows_path = corpus.windows(request.split);
    let windows = read_windows(&read(&windows_path)?).map_err(|e| format!("{}: {e}", windows_path.display()))?;
    let jobs = jobs(&windows, request.max_probes);
    let made_by = check_builds(&ctxctl_bin, &jobs)?;

    let probes = jobs.last().map_or(0, |job| job.probe_number);
    let archives = corpus.archives();
    let next = AtomicUsize::new(0);
    let records = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..request.concurrency.clamp(1, 8) {
            scope.spawn(|| {
                while let Some(&job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    progress(Progress::Started { job, harness, probes });
                    let record = execute_probe(harness, &ctxctl_bin, &archives, &model, job.window, job.probe, job.arm);
                    progress(Progress::Finished(&record));
                    records.lock().unwrap_or_else(PoisonError::into_inner).push(record);
                }
            });
        }
    });

    let report = aggregate_report(EvalRun {
        harness: Some(harness),
        made_by: Some(made_by),
        model,
        gates: EvalGates::default(),
        records: records.into_inner().unwrap_or_else(PoisonError::into_inner),
    });
    let path = request.output.unwrap_or_else(|| corpus.results(request.split, harness));
    save(report, path)
}

fn jobs(windows: &[ReplayWindow], max_probes: usize) -> Vec<Job<'_>> {
    let probes = windows
        .iter()
        .flat_map(|window| window.probes.iter().map(move |probe| (window, probe)));
    (1..)
        .zip(probes.take(max_probes))
        .flat_map(|(probe_number, (window, probe))| {
            EvalArm::ALL.map(|arm| Job {
                probe_number,
                window,
                probe,
                arm,
            })
        })
        .collect()
}

/// What made the windows of each harness's sessions, once `ctxctl` is known to be the same build.
fn check_builds(ctxctl_bin: &Path, jobs: &[Job<'_>]) -> Result<BTreeMap<Harness, MadeBy>, String> {
    let mut made_by = BTreeMap::new();
    for Job { window, .. } in jobs {
        if made_by.insert(window.harness, window.made_by.clone()).is_none() {
            check_ctxctl(ctxctl_bin, window)?;
        }
    }
    Ok(made_by)
}

fn default_model_for(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "opus",
        Harness::Codex => "gpt-6.2-sol",
        Harness::Agy => "gemini-4-neon-medium",
    }
}

/// Works a saved run's figures out again, so that an older file gets those of this build.
pub fn report(results: &Path) -> Result<EvalRunReport, String> {
    let run: EvalRun = serde_json::from_str(&read(results)?)
        .map_err(|e| format!("{} isn't a results file: {e}", results.display()))?;
    Ok(aggregate_report(run))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::corpus::CandidateSession;

    /// A window as `extract` saves it, but for what made it.
    fn window(probes: &[&str]) -> Value {
        let probe = |id: &&str| {
            json!({"probe_id": id, "session_id": "codex:t", "category": "human_ask", "compaction_k": 1,
                "origin_window": 1, "source_seq": 1, "question": "?", "expected_tokens": ["a"]})
        };
        json!({
            "window_id": "codex:t#k1",
            "session_id": "codex:t",
            "session_key": {"Codex": {"thread_id": "t"}},
            "harness": "codex",
            "split": "dev",
            "project_lineage": "repo:demo",
            "transcript_path": "/work/rollout.jsonl",
            "compaction_k": 1,
            "cutoff_seq": 211,
            "native_summary": "summary",
            "domain_checkpoint": "summary",
            "stage1_injection": "injection",
            "probes": probes.iter().map(probe).collect::<Vec<_>>(),
        })
    }

    /// Goes through a run up to its first probe.
    fn run_without_probes(made_by: Option<Value>) -> Result<(), String> {
        let dir = TempDir::new().unwrap();
        let mut window = window(&[]);
        if let Some(made_by) = made_by {
            window["made_by"] = made_by;
        }
        fs::write(dir.path().join("windows-dev.json"), json!([window]).to_string()).unwrap();
        let request = RunRequest {
            split: Split::Dev,
            harness: Harness::Codex,
            model: None,
            max_probes: 0,
            concurrency: 1,
            ctxctl_bin: Some("/no/such/ctxctl".into()),
            output: None,
        };
        run(&CorpusDir::at(dir.path().into()), request, |_| {}).map(|_| ())
    }

    /// A Claude Code session that compacts once, after these prompts.
    fn session(id: &str, dir: &Path, prompts: &[&str]) -> CandidateSession {
        let prompt = |text: &&str| json!({"type": "user", "origin": {"kind": "human"}, "message": {"content": text}});
        let mut rows: Vec<Value> = prompts.iter().map(prompt).collect();
        rows.push(json!({"type": "system", "subtype": "compact_boundary", "content": "Conversation compacted"}));
        rows.push(json!({"type": "user", "isCompactSummary": true, "message": {"content": format!("What {id} did")}}));
        let transcript_path = dir.join(format!("{id}.jsonl"));
        fs::write(
            &transcript_path,
            rows.iter().map(|row| format!("{row}\n")).collect::<String>(),
        )
        .unwrap();
        CandidateSession {
            canonical_id: format!("claude:{id}"),
            session_key: format!("claude:{id}").parse().unwrap(),
            harness: Harness::Claude,
            project_lineage: "repo:demo".into(),
            transcript_path,
            compaction_count: 1,
            total_events: rows.len(),
            bytes: 1_000,
            split: Split::Dev,
        }
    }

    #[test]
    fn a_question_is_asked_once_in_a_set_however_many_sessions_it_comes_from() {
        let dir = TempDir::new().unwrap();
        let retry = "Check the retry in src/retry.rs";
        let mut sessions: Vec<_> = (1..=9)
            .map(|n| session(&format!("copy-{n}"), dir.path(), &[retry]))
            .collect();
        sessions.push(session(
            "longer",
            dir.path(),
            &[retry, "Its port is set in deploy/port.toml"],
        ));
        sessions.push(session("other", dir.path(), &["Rename every column of docs/schema.md"]));
        let corpus = CorpusDir::at(dir.path().into());
        let manifest = CorpusManifest {
            generated_unix_secs: 0,
            sessions,
        };
        fs::write(corpus.manifest(), json!(manifest).to_string()).unwrap();
        let request = ExtractRequest {
            split: Split::Dev,
            max_windows: 3,
            max_per_session: 1,
            max_probes_per_window: 6,
        };

        let extraction = extract(&AppConfig::rooted_at(dir.path()), &corpus, &request).unwrap();

        let saved = read_windows(&read(&extraction.windows.path).unwrap()).unwrap();
        let answers: Vec<(&str, Vec<&str>)> = saved
            .iter()
            .flat_map(|window| &window.probes)
            .map(|probe| {
                let expected = probe.expected_tokens.iter().map(String::as_str);
                (probe.session_id.as_str(), expected.collect())
            })
            .collect();
        assert_eq!(
            answers,
            [
                ("claude:copy-1", vec!["src/retry.rs"]),
                ("claude:copy-1", vec!["retry", "src/retry.rs"]),
                ("claude:longer", vec!["deploy/port.toml"]),
                ("claude:other", vec!["docs/schema.md"]),
                ("claude:other", vec!["Rename", "every", "column"]),
            ]
        );
        // Both probes of each of the other eight copies, and of the longer session.
        assert_eq!(extraction.left_out.repeated_probes, 18);
        // They share the first prompt. Each has a summary of its own.
        assert_eq!(
            extraction.related_sessions,
            [RelatedSessions {
                sessions: ["claude:copy-1".into(), "claude:longer".into()],
                shared_pct: 50.0
            }]
        );
    }

    #[test]
    fn a_run_asks_each_of_the_first_probes_in_every_arm() {
        let made_by = json!(MadeBy::this_build(Harness::Codex));
        let windows: Vec<ReplayWindow> = [&["a", "b"][..], &[], &["c", "d"]]
            .map(|probes| {
                let mut window = window(probes);
                window["made_by"] = made_by.clone();
                serde_json::from_value(window).unwrap()
            })
            .into();
        let asked = |max_probes| -> Vec<(usize, &str, EvalArm)> {
            jobs(&windows, max_probes)
                .iter()
                .map(|job| (job.probe_number, job.probe.probe_id.as_str(), job.arm))
                .collect()
        };
        let in_every_arm = |probes: &[(usize, &'static str)]| -> Vec<(usize, &str, EvalArm)> {
            let arms = |&(number, id)| EvalArm::ALL.map(|arm| (number, id, arm));
            probes.iter().flat_map(arms).collect()
        };
        assert_eq!(asked(0), []);
        assert_eq!(asked(3), in_every_arm(&[(1, "a"), (2, "b"), (3, "c")]));
        assert_eq!(asked(9), in_every_arm(&[(1, "a"), (2, "b"), (3, "c"), (4, "d")]));
    }

    #[test]
    fn a_run_refuses_windows_that_other_versions_made() {
        let ours = json!(MadeBy::this_build(Harness::Codex));
        assert_eq!(run_without_probes(Some(ours.clone())), Ok(()));

        let refused = run_without_probes(None).unwrap_err();
        assert!(refused.contains("codex:t#k1 doesn't say what made it"), "{refused}");
        assert!(refused.contains("replay extract"), "{refused}");
        for (name, other) in [
            ("ctxctl", json!("0.0.1")),
            ("schema", json!(0)),
            ("parser", json!(3)),
            ("redactor", json!(0)),
        ] {
            let mut theirs = ours.clone();
            theirs[name] = other.clone();
            let refused = run_without_probes(Some(theirs)).unwrap_err();
            let difference = format!("({name} {}, not ", other.to_string().trim_matches('"'));
            assert!(refused.contains(&difference), "{refused}");
        }
    }
}
