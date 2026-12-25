use std::fmt;

use ctxctl_app::ArchiveVersions;
use ctxctl_domain::Harness;
use serde::{Deserialize, Serialize};

/// What made a replay window. Its cutoff and probes name events by number, and another parser numbers
/// them differently. ctxctl words its post-compaction message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeBy {
    pub ctxctl: String,
    schema: u32,
    parser: u32,
    redactor: u32,
}

impl MadeBy {
    pub fn this_build(harness: Harness) -> Self {
        let ArchiveVersions {
            schema,
            parser,
            redactor,
        } = ArchiveVersions::of_this_build(harness);
        Self {
            // The workspace gives every crate the same version.
            ctxctl: env!("CARGO_PKG_VERSION").into(),
            schema,
            parser,
            redactor,
        }
    }

    fn named(&self) -> [(&'static str, String); 4] {
        let Self {
            ctxctl,
            schema,
            parser,
            redactor,
        } = self;
        [
            ("ctxctl", ctxctl.clone()),
            ("schema", schema.to_string()),
            ("parser", parser.to_string()),
            ("redactor", redactor.to_string()),
        ]
    }

    /// Each version that isn't this build's, beside the one that is. `None` if they are all the same.
    pub fn differences(&self, this_build: &Self) -> Option<String> {
        let differences: Vec<String> = self
            .named()
            .into_iter()
            .zip(this_build.named())
            .filter(|(theirs, ours)| theirs != ours)
            .map(|((name, theirs), (_, ours))| format!("{name} {theirs}, not {ours}"))
            .collect();
        (!differences.is_empty()).then(|| differences.join("; "))
    }
}

impl fmt::Display for MadeBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let versions = self.named().map(|(name, version)| format!("{name} {version}"));
        f.write_str(&versions.join(", "))
    }
}
