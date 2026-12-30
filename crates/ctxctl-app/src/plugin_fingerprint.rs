//! What Codex remembers a plugin by when the user trusts its hooks. It stops running them once any
//! file of the plugin changes, so each update of ctxctl ends the trust.

use std::path::Path;
use std::{fs, io};

use sha2::{Digest, Sha256};

/// The `trusted_content_hash` that Codex would store for the plugin installed in `root`, as its
/// `plugin_fingerprint.rs` makes it. It has no command that prints it.
pub(crate) fn plugin_fingerprint(root: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"codex-plugin-bundle-v1");
    add(root, Path::new(""), &mut hash)?;
    let digits = hash.finalize().into_iter().flat_map(|byte| [byte >> 4, byte & 0xf]);
    let hex = digits.filter_map(|digit| char::from_digit(digit.into(), 16));
    Ok("sha256:".chars().chain(hex).collect())
}

/// Adds an entry, and after a directory everything in it, by name.
fn add(root: &Path, relative: &Path, hash: &mut Sha256) -> io::Result<()> {
    let name = relative.file_name().unwrap_or_default().as_encoded_bytes();
    if [&b"__pycache__"[..], b".venv"].contains(&name) || name.ends_with(b".pyc") || name.ends_with(b".egg-info") {
        return Ok(());
    }
    add_sized(relative.as_os_str().as_encoded_bytes(), hash);
    let path = root.join(relative);
    let kind = fs::symlink_metadata(&path)?.file_type();
    if kind.is_dir() {
        hash.update(b"directory");
        let mut names = fs::read_dir(&path)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        names.iter().try_for_each(|name| add(root, &relative.join(name), hash))
    } else if kind.is_file() {
        hash.update(b"file");
        add_sized(&fs::read(&path)?, hash);
        Ok(())
    } else {
        // Codex refuses these, and runs no hook of the plugin.
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn add_sized(bytes: &[u8], hash: &mut Sha256) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}
