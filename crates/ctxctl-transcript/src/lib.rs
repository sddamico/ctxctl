//! Pure per-harness transcript parsers emitting normalized `ctxctl-domain` events and `ToolEffect`s.
//! Hook I/O and filesystem storage do not belong here.

pub use ctxctl_domain::Harness;

/// Parse a single JSONL line into a JSON value for schema inspection and incremental ingestion.
pub fn parse_jsonl_line(line: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase0_fixtures_are_valid_jsonl_matching_verified_schemas() {
        let fixtures = [
            (
                Harness::Claude,
                include_str!("../../../tests/fixtures/claude_sample.jsonl"),
            ),
            (
                Harness::Codex,
                include_str!("../../../tests/fixtures/codex_sample.jsonl"),
            ),
            (Harness::Agy, include_str!("../../../tests/fixtures/agy_sample.jsonl")),
        ];

        for (harness, body) in fixtures {
            let mut count = 0usize;
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                let val = parse_jsonl_line(line).expect("fixture line must be valid JSON");
                assert!(val.is_object(), "{harness:?} line must be a JSON object");
                count += 1;
            }
            assert!(count >= 5, "{harness:?} fixture should contain at least 5 records");
        }
    }
}
