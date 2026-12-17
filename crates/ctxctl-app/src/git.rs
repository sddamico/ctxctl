use std::path::{Path, PathBuf};
use std::process::Command;

use ctxctl_domain::WorkspaceSnapshot;

/// Capture a timestamped shared-checkout git observation (never merged into per-session `ArtifactTrail`).
pub fn observe_workspace(cwd: &Path) -> WorkspaceSnapshot {
    if !cwd.exists() {
        return WorkspaceSnapshot::Unavailable {
            reason: "working directory does not exist".into(),
        };
    }
    let git_dir_out = match Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--git-dir"])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            return WorkspaceSnapshot::Unavailable {
                reason: format!("git invocation failed: {e}"),
            };
        }
    };
    if !git_dir_out.status.success() {
        return WorkspaceSnapshot::NotARepo;
    }

    let raw_git_dir = String::from_utf8_lossy(&git_dir_out.stdout).trim().to_string();
    let git_dir = if Path::new(&raw_git_dir).is_absolute() {
        PathBuf::from(raw_git_dir)
    } else {
        cwd.join(raw_git_dir)
    };

    for (marker, op) in [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ] {
        if git_dir.join(marker).exists() {
            return WorkspaceSnapshot::OperationInProgress {
                operation: op.to_string(),
            };
        }
    }

    let head = git_stdout(cwd, &["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unborn".into());
    let branch_raw = git_stdout(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let status_out = git_stdout_raw(cwd, &["status", "--porcelain"]).unwrap_or_default();
    let changed_paths: Vec<String> = status_out
        .lines()
        .filter(|l| l.len() > 3)
        .map(|l| l[3..].trim().to_string())
        .take(50)
        .collect();

    if branch_raw.as_deref() == Some("HEAD") {
        return WorkspaceSnapshot::Detached {
            head,
            dirty: !changed_paths.is_empty(),
        };
    }

    if changed_paths.is_empty() {
        WorkspaceSnapshot::Clean {
            branch: branch_raw,
            head,
        }
    } else {
        WorkspaceSnapshot::Dirty {
            branch: branch_raw,
            head,
            changed_paths,
        }
    }
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    git_stdout_raw(cwd, args).map(|s| s.trim().to_string())
}

fn git_stdout_raw(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(cwd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn porcelain_status_preserves_first_char_of_modified_tracked_file() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["init", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["config", "user.email", "test@example.com"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["config", "user.name", "Test"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("Cargo.lock"), "v1\n").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["add", "Cargo.lock"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["commit", "-m", "init"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("Cargo.lock"), "v2\n").unwrap();

        let snap = observe_workspace(repo);
        match snap {
            WorkspaceSnapshot::Dirty { changed_paths, .. } => {
                assert_eq!(changed_paths, vec!["Cargo.lock"]);
            }
            other => panic!("expected Dirty, got {other:?}"),
        }
    }
}
