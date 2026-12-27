use std::io;
use std::path::Path;
use std::process::Command;

use ctxctl_domain::{Redactor, WorkspaceSnapshot};
use thiserror::Error;

const MAX_LISTED_PATHS: usize = 50;
const MAX_REASON_CHARS: usize = 200;

/// Capture a timestamped shared-checkout git observation (never merged into per-session `ArtifactTrail`).
pub fn observe_workspace(cwd: &Path) -> WorkspaceSnapshot {
    observe(cwd).unwrap_or_else(|failure| match failure {
        GitFailure::NotARepo => WorkspaceSnapshot::NotARepo,
        GitFailure::NoDirectory | GitFailure::NotRun(_) | GitFailure::Failed { .. } => WorkspaceSnapshot::Unavailable {
            reason: failure.to_string(),
        },
    })
}

fn observe(cwd: &Path) -> Result<WorkspaceSnapshot, GitFailure> {
    if !cwd.exists() {
        return Err(GitFailure::NoDirectory);
    }
    // `join` keeps an absolute path as it is.
    let git_dir = cwd.join(git_stdout(cwd, &["rev-parse", "--git-dir"])?.trim());
    for (marker, op) in [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ] {
        if git_dir.join(marker).exists() {
            return Ok(WorkspaceSnapshot::OperationInProgress {
                operation: op.to_string(),
            });
        }
    }

    let (head, branch) = match git_stdout(cwd, &["rev-parse", "--quiet", "--verify", "--short", "HEAD"]) {
        Ok(head) => {
            let branch = git_stdout(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
            (head.trim().to_string(), Some(redacted(&branch)))
        }
        // With `--quiet --verify`, this only means that there is no commit yet.
        Err(GitFailure::Failed { exit_code: Some(1), .. }) => ("unborn".to_string(), None),
        Err(failure) => return Err(failure),
    };
    let status = git_stdout(cwd, &["status", "--porcelain"])?;
    let changed: Vec<&str> = status.lines().filter_map(|line| line.get(3..)).collect();

    Ok(if branch.as_deref() == Some("HEAD") {
        WorkspaceSnapshot::Detached {
            head,
            dirty: !changed.is_empty(),
        }
    } else if changed.is_empty() {
        WorkspaceSnapshot::Clean { branch, head }
    } else {
        WorkspaceSnapshot::Dirty {
            branch,
            head,
            changed_count: Some(changed.len()),
            changed_paths: changed.into_iter().take(MAX_LISTED_PATHS).map(redacted).collect(),
        }
    })
}

/// The name of a branch or a file, which can hold a secret like any other text.
fn redacted(name: &str) -> String {
    Redactor.redact(name.trim()).into_inner()
}

#[derive(Debug, Error)]
enum GitFailure {
    #[error("not a git repository")]
    NotARepo,
    #[error("working directory does not exist")]
    NoDirectory,
    #[error("git invocation failed: {0}")]
    NotRun(io::Error),
    #[error("git {command} failed: {said}")]
    Failed {
        command: &'static str,
        exit_code: Option<i32>,
        said: String,
    },
}

fn git_stdout(cwd: &Path, args: &[&'static str]) -> Result<String, GitFailure> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        // Only the message tells a folder outside any checkout from one that git can't read.
        .env("LC_ALL", "C")
        .output()
        .map_err(GitFailure::NotRun)?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    // A linked worktree whose repository is gone gets the same message with a path instead of this.
    if stderr.starts_with("fatal: not a git repository (or any") {
        return Err(GitFailure::NotARepo);
    }
    let said = stderr.lines().find(|line| line.starts_with("fatal:"));
    let said = Redactor.redact(said.unwrap_or("no error message"));
    Err(GitFailure::Failed {
        command: args.first().copied().unwrap_or_default(),
        exit_code: out.status.code(),
        said: said.slice_chars(0, MAX_REASON_CHARS).0.into_inner(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::REDACTED_MARKER;
    use std::fs;
    use tempfile::TempDir;

    fn git(repo: &Path, args: &[&str]) {
        let config = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        let status = Command::new("git").arg("-C").arg(repo).args(config).args(args).status();
        assert!(status.unwrap().success());
    }

    /// A checkout of `main` with one commit, which holds `Cargo.lock`.
    fn checkout() -> TempDir {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("Cargo.lock"), "v1\n").unwrap();
        git(tmp.path(), &["init", "-b", "main"]);
        git(tmp.path(), &["add", "Cargo.lock"]);
        git(tmp.path(), &["commit", "-m", "init"]);
        tmp
    }

    #[test]
    fn porcelain_status_preserves_first_char_of_modified_tracked_file() {
        let repo = checkout();
        fs::write(repo.path().join("Cargo.lock"), "v2\n").unwrap();

        let WorkspaceSnapshot::Dirty { changed_paths, .. } = observe_workspace(repo.path()) else {
            panic!("expected a dirty checkout");
        };
        assert_eq!(changed_paths, vec!["Cargo.lock"]);
    }

    #[test]
    fn a_snapshot_says_what_is_checked_out() {
        let repo = checkout();
        let WorkspaceSnapshot::Clean { branch, head } = observe_workspace(repo.path()) else {
            panic!("expected a clean checkout");
        };
        assert_eq!(branch.as_deref(), Some("main"));

        git(repo.path(), &["checkout", "--detach", &head]);
        fs::write(repo.path().join("new.rs"), "").unwrap();
        assert_eq!(
            observe_workspace(repo.path()),
            WorkspaceSnapshot::Detached { head, dirty: true }
        );
    }

    #[test]
    fn a_secret_in_the_name_of_a_branch_or_a_file_is_hidden() {
        let repo = checkout();
        let secret = "ghp_fakefakefakefake";
        git(repo.path(), &["checkout", "-b", &format!("use-{secret}")]);
        fs::write(repo.path().join(secret), "").unwrap();
        let WorkspaceSnapshot::Dirty {
            branch, changed_paths, ..
        } = observe_workspace(repo.path())
        else {
            panic!("expected a dirty checkout");
        };
        assert_eq!(branch, Some(format!("use-{REDACTED_MARKER}")));
        assert_eq!(changed_paths, [REDACTED_MARKER]);
    }

    #[test]
    fn a_checkout_that_git_cannot_read_is_unavailable() {
        let unreadable = |file: &str| {
            let repo = checkout();
            fs::write(repo.path().join("Cargo.lock"), "v2\n").unwrap();
            fs::write(repo.path().join(".git").join(file), "[broken").unwrap();
            observe_workspace(repo.path())
        };
        for file in ["index", "config"] {
            let snapshot = unreadable(file);
            let WorkspaceSnapshot::Unavailable { reason } = &snapshot else {
                panic!("expected a broken {file} to be reported, got {snapshot:?}");
            };
            assert!(reason.contains(file), "{reason}");
        }
    }

    #[test]
    fn a_folder_outside_any_checkout_is_not_a_failure() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(observe_workspace(tmp.path()), WorkspaceSnapshot::NotARepo);

        git(tmp.path(), &["init", "-b", "main"]);
        let WorkspaceSnapshot::Clean { head, .. } = observe_workspace(tmp.path()) else {
            panic!("expected a checkout with no commits to be clean");
        };
        assert_eq!(head, "unborn");
    }

    #[test]
    fn every_changed_path_is_counted_and_only_the_first_are_listed() {
        let repo = checkout();
        for n in 0..300 {
            fs::write(repo.path().join(format!("{n}.rs")), "").unwrap();
        }
        let WorkspaceSnapshot::Dirty {
            changed_paths,
            changed_count,
            ..
        } = observe_workspace(repo.path())
        else {
            panic!("expected a dirty checkout");
        };
        assert_eq!(changed_count, Some(300));
        assert_eq!(changed_paths.len(), MAX_LISTED_PATHS);
    }
}
