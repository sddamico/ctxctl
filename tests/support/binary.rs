//! The `ctxctl` that a test runs.

use std::env;
use std::ffi::OsString;

/// The build in this checkout, or the one that `CTXCTL_TEST_BINARY` names, such as Blood's.
pub fn ctxctl() -> OsString {
    env::var_os("CTXCTL_TEST_BINARY").unwrap_or_else(|| env!("CARGO_BIN_EXE_ctxctl").into())
}
