//! The text that hooks put in front of the model. `ctxctl-eval` replays sessions with the same text.

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; the hooks answer on stdout"
)]

mod meter;
mod post_compaction;

pub use meter::meter_line;
pub use post_compaction::{post_compaction_message, trail_lines};
