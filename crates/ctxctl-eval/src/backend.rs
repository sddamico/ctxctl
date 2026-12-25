//! What every module here needs to call `ctxctl-app`.

use std::error::Error;
use std::iter::successors;
use std::path::PathBuf;
use std::sync::Arc;

use ctxctl_app::{AppConfig, CtxApp, SystemClock};

/// An app with archives of its own, apart from those of the live sessions.
pub fn open_app(config: &AppConfig, state_dir: PathBuf) -> Result<CtxApp, String> {
    let mut config = config.clone();
    config.state_dir = state_dir;
    CtxApp::open(config, Arc::new(SystemClock)).map_err(|e| with_causes(&e))
}

/// An error and what caused it. An `AppError` leaves out what went wrong in the archive.
pub fn with_causes(err: &(dyn Error + 'static)) -> String {
    let chain: Vec<String> = successors(Some(err), |&err| err.source())
        .map(ToString::to_string)
        .collect();
    chain.join(": ")
}
