use ctxctl_domain::Harness;
use ctxctl_store::MadeBy;

/// The versions that decide what a transcript becomes in its archive: which rows are events, and so what
/// number each has, and what their text is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveVersions {
    pub schema: u32,
    pub parser: u32,
    pub redactor: u32,
}

impl ArchiveVersions {
    /// What this build makes a harness's archives with.
    pub fn of_this_build(harness: Harness) -> Self {
        let MadeBy {
            schema,
            parser,
            redactor,
        } = MadeBy::this_build(harness);
        Self {
            schema,
            parser,
            redactor,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ctxctl_domain::{InspectDetail, ReadCutoff, SessionKey};
    use tempfile::TempDir;

    use super::*;
    use crate::tests::make_app;
    use crate::{InspectRequest, PinnedSession};

    #[test]
    fn an_archive_is_named_after_the_versions_that_made_it() {
        for key in ["claude:s", "codex:t", "agy:c"] {
            let tmp = TempDir::new().unwrap();
            let transcript_path = tmp.path().join("transcript.jsonl");
            fs::write(&transcript_path, "").unwrap();
            let key: SessionKey = key.parse().unwrap();
            let harness = key.harness();
            let app = make_app(&tmp, 0);
            let pinned = PinnedSession {
                key,
                transcript_path,
                cutoff: ReadCutoff::Live,
                reader: None,
            };
            let request = InspectRequest {
                detail: InspectDetail::Summary,
                limit: None,
            };
            app.inspect(pinned.bind(), request).unwrap();

            let archives: Vec<String> = fs::read_dir(app.config().state_dir.join("sessions"))
                .unwrap()
                .map(|file| file.unwrap().file_name().into_string().unwrap())
                .collect();
            let ArchiveVersions {
                schema,
                parser,
                redactor,
            } = ArchiveVersions::of_this_build(harness);
            let [archive] = archives.as_slice() else {
                panic!("{harness:?}: {archives:?}")
            };
            assert!(
                archive.ends_with(&format!("-{schema}.{parser}.{redactor}.db")),
                "{harness:?}: {archive}"
            );
        }
    }
}
