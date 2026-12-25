//! Runs `ctxctl doctor` as a person does, and checks what it prints and its exit code.

#![expect(clippy::unwrap_used, reason = "a panic is how a test fails")]
#![expect(clippy::disallowed_methods, reason = "the tests write files and run the binary")]

#[path = "../../../tests/support/binary.rs"]
mod binary;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

/// Runs `ctxctl` with nothing but `bin` on its `PATH`.
fn ctxctl(home: &Path, args: &[&str]) -> Output {
    Command::new(binary::ctxctl())
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", home.join("bin"))
        .env("CTXCTL_STATE_DIR", home.join("state"))
        .current_dir(home)
        .output()
        .unwrap()
}

/// Whether doctor exited 0, and what it printed.
fn doctor(home: &Path) -> (bool, String) {
    let out = ctxctl(home, &["doctor", "codex"]);
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn doctor_fails_while_another_user_can_read_the_archive() {
    let tmp = TempDir::new().unwrap();
    let [state, bin] = ["state", "bin"].map(|dir| tmp.path().join(dir));
    // Any program that answers `--version` will do.
    fs::create_dir(&bin).unwrap();
    symlink(binary::ctxctl(), bin.join("codex")).unwrap();
    assert!(ctxctl(tmp.path(), &["inspect"]).status.success());
    let session = state.join("sessions/one.db");
    fs::write(&session, "").unwrap();
    set_mode(&session, 0o600);

    let (healthy, report) = doctor(tmp.path());
    assert!(healthy, "{report}");

    set_mode(&state, 0o777);
    set_mode(&session, 0o666);
    // Twice, because a check that repairs what it reports finds nothing the second time.
    for _ in 0..2 {
        let (healthy, report) = doctor(tmp.path());
        assert!(!healthy, "{report}");
        for (path, mode) in [(&state, "0777"), (&session, "0666")] {
            let path = format!("{} ", path.display());
            let line = report.lines().find(|line| line.contains(&path));
            assert!(
                line.is_some_and(|line| line.contains("[fail]") && line.contains(mode)),
                "{path}{report}"
            );
        }
    }
}

#[test]
fn doctor_fails_without_the_harness_and_leaves_no_archive_behind() {
    let tmp = TempDir::new().unwrap();
    let (healthy, report) = doctor(tmp.path());
    assert!(!healthy, "{report}");
    assert!(report.contains("[fail] `codex`"), "{report}");
    assert!(!tmp.path().join("state").exists());
}
