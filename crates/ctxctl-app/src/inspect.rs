//! What a session holds and how full it is.

use ctxctl_domain::{
    ArtifactTrail, CompactionGeneration, CompactionLimit, EventSeq, EventSummary, InspectDetail, RedactedName,
    SkippedRows, TrailOmitted, UsageSnapshot, WorkspaceSnapshot,
};
use ctxctl_store::{EventOrder, RecordedUsage, SessionArchive};

use crate::{AppError, BoundSession, CtxApp};

/// What `context_inspect` was asked for. The backend fills in what the caller leaves out.
#[derive(Clone, Copy, Debug)]
pub struct InspectRequest {
    pub detail: InspectDetail,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InspectResult {
    pub indexed_through: Option<EventSeq>,
    pub total_events: usize,
    pub compaction_generation: CompactionGeneration,
    pub estimated_active_tokens: u64,
    pub model: Option<RedactedName>,
    pub last_usage: Option<UsageSnapshot>,
    pub usage: ContextUsage,
    pub detail: InspectedDetail,
}

/// One case per `InspectDetail`.
#[derive(Clone, Debug, PartialEq)]
pub enum InspectedDetail {
    Summary(SkippedRows),
    Turns(Vec<EventSummary>),
    Largest(Vec<EventSummary>),
    Trail {
        trail: ArtifactTrail,
        omitted: TrailOmitted,
        workspace: Option<WorkspaceSnapshot>,
    },
}

/// How much a session can hold and what it has cost, as far as its model and settings say.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextUsage {
    pub context_window: Option<u64>,
    /// Left out if the window is smaller.
    pub compaction_limit: Option<CompactionLimit>,
    pub estimated_cost_usd: Option<f64>,
}

impl CtxApp {
    pub fn inspect(&self, session: BoundSession, request: InspectRequest) -> Result<InspectResult, AppError> {
        let archive = self.up_to_date_archive(&session)?;
        let counts = archive.event_counts()?;
        let recorded = archive.recorded_usage()?;
        Ok(InspectResult {
            indexed_through: counts.indexed_through,
            total_events: counts.total,
            compaction_generation: counts.compactions,
            estimated_active_tokens: counts.estimated_active_tokens,
            last_usage: recorded.usage.last(),
            usage: self.context_usage(&session, &recorded)?,
            model: recorded.model,
            detail: self.inspect_detail(&session, &archive, request)?,
        })
    }

    fn inspect_detail(
        &self,
        session: &BoundSession,
        archive: &SessionArchive,
        request: InspectRequest,
    ) -> Result<InspectedDetail, AppError> {
        let limits = self.config.limits;
        let limit = request.limit.unwrap_or(limits.default_inspect_limit);
        let events = |order| archive.list_events(order, limit, limits.event_preview_chars);
        Ok(match request.detail {
            InspectDetail::Summary => InspectedDetail::Summary(archive.skipped_rows()?),
            InspectDetail::Turns => InspectedDetail::Turns(events(EventOrder::Oldest)?),
            InspectDetail::Largest => InspectedDetail::Largest(events(EventOrder::Heaviest)?),
            InspectDetail::Trail => {
                let (trail, omitted) = archive.artifact_trail()?.bounded(
                    limit.max(limits.inspect_trail_mutations),
                    limit.min(limits.inspect_trail_max_reads),
                    limit.min(limits.inspect_trail_max_execs),
                );
                InspectedDetail::Trail {
                    trail,
                    omitted,
                    workspace: self.store.latest_workspace_snapshot(session.key(), session.cutoff())?,
                }
            }
        })
    }

    pub(crate) fn context_usage(
        &self,
        session: &BoundSession,
        recorded: &RecordedUsage,
    ) -> Result<ContextUsage, AppError> {
        let harness = session.key().harness();
        let model = recorded.model.as_ref().map(RedactedName::as_str);
        let reported_window = self.reported_window(session, model)?;
        let known_window = recorded.context_window.or(reported_window).or_else(|| {
            let spec = self.catalog.lookup(model?)?;
            Some(spec.context_window)
        });
        let limits = &self.config.context_limits;
        let context_window = limits.window(harness, known_window);
        Ok(ContextUsage {
            context_window,
            compaction_limit: limits.compaction(harness, model, context_window),
            estimated_cost_usd: self.catalog.estimate_cost_usd(&recorded.usage),
        })
    }

    /// The window reported with this call or hook, whatever model the last reply names, because the
    /// transcript is written later. One reported earlier counts only while the replies come from its model.
    fn reported_window(&self, session: &BoundSession, model: Option<&str>) -> Result<Option<u64>, AppError> {
        if let Some(window) = session.reported_window() {
            return Ok(Some(window.tokens));
        }
        let latest = self.store.latest_reported_window(session.key(), session.cutoff())?;
        let in_use = latest.filter(|window| model.is_some_and(|m| self.catalog.is_same_model(m, &window.model)));
        Ok(in_use.map(|window| window.tokens))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{FixedClock, claude_session, make_app};
    use crate::{AppConfig, CallIdentity, ContextLimits, HookIdentity, PinnedSession};
    use ctxctl_domain::{EffectStatus, ReadCutoff, ReportedWindow, SessionKey, ToolEffect};
    use serde_json::json;
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn the_meter_and_inspect_give_the_same_window_limit_and_cost() {
        let tmp = TempDir::new().unwrap();
        let config = AppConfig {
            context_limits: ContextLimits {
                claude_unknown_model_window: Some(262_144),
                claude_compact: Some(200_000),
                ..Default::default()
            },
            ..AppConfig::rooted_at(tmp.path())
        };
        let app = CtxApp::open(config, Arc::new(FixedClock(1_700_000_000))).unwrap();
        for (model, window, priced) in [("local", 262_144, false), ("claude-opus-5-6", 1_000_000, true)] {
            let path = tmp.path().join(format!("{model}.jsonl"));
            let turn = json!({
                "type": "assistant",
                "message": {
                    "id": "msg_01",
                    "role": "assistant",
                    "model": model,
                    "content": [{"type": "text", "text": "done"}],
                    "usage": {"input_tokens": 26_214, "output_tokens": 5}
                }
            });
            fs::write(&path, format!("{turn}\n")).unwrap();
            let session = || claude_session(model, &path);
            let meter = app.turn_started(session()).unwrap().unwrap();
            let summary = InspectRequest {
                detail: InspectDetail::Summary,
                limit: None,
            };
            let usage = app.inspect(session(), summary).unwrap().usage;
            // Claude Code recognizes only its own models, and takes the declared window for any other.
            assert_eq!(usage.context_window, Some(window));
            assert_eq!(usage.estimated_cost_usd.is_some(), priced);
            assert!(usage.compaction_limit.is_some());
            assert_eq!(
                usage,
                ContextUsage {
                    context_window: meter.context_window,
                    compaction_limit: meter.compaction_limit,
                    estimated_cost_usd: meter.estimated_cost_usd,
                }
            );
        }
    }

    /// What the meter says after a reply, and what inspect says when it is called next.
    fn windows(app: &CtxApp, transcript: &Path, hook: Option<(&str, u64)>, reply: (u32, &str)) -> [Option<u64>; 2] {
        let (id, model) = (format!("msg_{}", reply.0), reply.1);
        let row = json!({"type": "assistant", "message": {"role": "assistant", "id": id, "model": model,
            "usage": {"input_tokens": 1_000}, "content": [{"type": "text", "text": "done"}]}});
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(transcript)
            .unwrap();
        writeln!(file, "{row}").unwrap();

        let session = || {
            let identity = HookIdentity::Claude {
                session_id: "s1".into(),
                agent_id: None,
                main_transcript: transcript.into(),
                window: hook.map(|(model, tokens)| ReportedWindow {
                    model: model.into(),
                    tokens,
                }),
            };
            identity.bind().unwrap()
        };
        let meter = app.turn_started(session()).unwrap().unwrap();
        app.bind_claude_tool_call("toolu_1", session()).unwrap();
        let call = CallIdentity::ClaudeToolUse {
            tool_use_id: "toolu_1".into(),
        };
        let request = InspectRequest {
            detail: InspectDetail::Summary,
            limit: None,
        };
        let inspected = app.inspect(app.bind_call(call).unwrap(), request).unwrap();
        [meter.context_window, inspected.usage.context_window]
    }

    #[test]
    fn the_window_is_the_reported_one_while_its_model_is_in_use() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 100);
        let transcript = tmp.path().join("s1.jsonl");
        for (id, (hook, reply, window)) in [
            // Nothing else knows the window of a model that isn't hosted.
            (Some(("local", 131_072)), "qwen", Some(131_072)),
            // A prompt's hook reports nothing.
            (None, "qwen", Some(131_072)),
            // Another model since then.
            (None, "claude-haiku-4-5-20251001", Some(200_000)),
            (
                Some(("claude-haiku-4-5", 180_000)),
                "claude-haiku-4-5-20251001",
                Some(180_000),
            ),
            (None, "claude-haiku-4-5-20251001", Some(180_000)),
            // The transcript still ends with a reply of the model before the switch.
            (
                Some(("claude-sonnet-4-5[1m]", 1_000_000)),
                "claude-haiku-4-5-20251001",
                Some(1_000_000),
            ),
            (None, "claude-sonnet-4-5-20250929", Some(1_000_000)),
            (None, "qwen", None),
        ]
        .into_iter()
        .enumerate()
        {
            let id = u32::try_from(id).unwrap();
            assert_eq!(
                windows(&app, &transcript, hook, (id, reply)),
                [window; 2],
                "{id} {hook:?} {reply}"
            );
        }

        let pinned = PinnedSession {
            key: SessionKey::Claude {
                session_id: "s1".into(),
                agent_id: None,
            },
            transcript_path: transcript,
            cutoff: ReadCutoff::At(EventSeq(7)),
            reader: None,
        };
        let request = InspectRequest {
            detail: InspectDetail::Summary,
            limit: None,
        };
        let usage = app.inspect(pinned.bind(), request).unwrap().usage;
        assert_eq!(
            usage.context_window,
            Some(200_000),
            "nothing says when a window was reported"
        );
    }

    #[test]
    fn empty_claude_tool_result_confirms_write_and_trail_inspect_bounds_reads_execs() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 100);
        let call = |id: &str, name: &str, path: &str| {
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": name, "input": {"file_path": path}}]}})
        };
        let mut rows = vec![
            call("w", "Write", "src/new_file.rs"),
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "w", "content": "", "is_error": false}]}}),
        ];
        rows.extend((0..45).map(|n| call(&format!("r_{n}"), "Read", &format!("src/r_{n}.rs"))));
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(
            &transcript,
            rows.iter().map(|row| format!("{row}\n")).collect::<String>(),
        )
        .unwrap();

        for (limit, reads_omitted) in [(10, 35), (200, 15)] {
            let request = InspectRequest {
                detail: InspectDetail::Trail,
                limit: Some(limit),
            };
            let result = app.inspect(claude_session("s1", &transcript), request).unwrap();
            let InspectedDetail::Trail { trail, omitted, .. } = result.detail else {
                panic!("expected the trail");
            };
            assert!(trail.entries.contains(&ToolEffect::Create {
                path: "src/new_file.rs".into(),
                status: EffectStatus::Confirmed,
            }));
            assert_eq!(
                omitted,
                TrailOmitted {
                    reads: reads_omitted,
                    ..TrailOmitted::default()
                }
            );
        }
    }

    #[test]
    fn a_session_is_priced_by_the_model_of_each_reply_up_to_the_cutoff() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 100);
        let transcript = tmp.path().join("claude.jsonl");
        let reply = |id: &str, model: &str| {
            json!({"type": "assistant", "message": {"role": "assistant", "id": id, "model": model,
                "usage": {"input_tokens": 1_000_000}, "content": [{"type": "text", "text": "done"}]}})
        };
        let rows = [
            reply("m1", "claude-opus-5-5"),
            reply("m2", "claude-haiku-5-5"),
            reply("m3", "local"),
        ];
        fs::write(&transcript, rows.map(|row| format!("{row}\n")).concat()).unwrap();
        for (seq, model, cost) in [
            (1, "claude-opus-5-5", Some(4.0)),
            (2, "claude-haiku-5-5", Some(4.1)),
            (3, "local", None),
        ] {
            let pinned = PinnedSession {
                key: SessionKey::Claude {
                    session_id: "s1".into(),
                    agent_id: None,
                },
                transcript_path: transcript.clone(),
                cutoff: ReadCutoff::At(EventSeq(seq)),
                reader: None,
            };
            let request = InspectRequest {
                detail: InspectDetail::Summary,
                limit: None,
            };
            let result = app.inspect(pinned.bind(), request).unwrap();
            assert_eq!(result.model.unwrap().as_str(), model);
            assert_eq!(result.last_usage.unwrap().input_tokens, 1_000_000);
            assert_eq!(result.usage.estimated_cost_usd, cost, "{model}");
        }
    }

    #[test]
    fn a_cutoff_hides_the_checkout_as_it_is_now() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 100);
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl"),
        )
        .unwrap();
        for (cutoff, shown) in [(ReadCutoff::Live, true), (ReadCutoff::At(EventSeq(3)), false)] {
            let pinned = PinnedSession {
                key: SessionKey::Claude {
                    session_id: "s1".into(),
                    agent_id: None,
                },
                transcript_path: transcript.clone(),
                cutoff,
                reader: None,
            };
            assert!(
                app.before_compaction(pinned.clone().bind(), Some(tmp.path()))
                    .is_empty()
            );
            let request = InspectRequest {
                detail: InspectDetail::Trail,
                limit: None,
            };
            let InspectedDetail::Trail { workspace, .. } = app.inspect(pinned.bind(), request).unwrap().detail else {
                panic!("expected the trail");
            };
            assert_eq!(workspace.is_some(), shown, "{cutoff:?}");
        }
    }
}
