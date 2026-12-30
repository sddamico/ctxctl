# `ctxctl` Engineering Guide

`ctxctl` is a Rust CLI, MCP server and plugin for Claude Code, Codex and Antigravity (`agy`). It gives an agent a searchable archive of its own session, the trail of files that session touched, and a one-line context meter.

Read [GLOSSARY.md](GLOSSARY.md) before introducing or renaming a domain concept, and update it when terms change. `CLAUDE.md` is a symlink to this file. Codex reads only the first 32 KiB of it.

## Workspace layering

`xtask`'s `layers` test enforces these dependencies:

```text
ctxctl-domain       Pure types, Provenance, ArtifactTrail fold, redaction,
       ▲            PolicyLimits, ModelCatalog, Clock, sealed errors. No I/O, SQLite or HTTP
       │
  ┌────┴────────────────┐
ctxctl-transcript   ctxctl-store
(pure harness       (registry.db + a file per session, transcript -> RedactedText,
 JSONL parsers ->    contentless word+trigram FTS5, IngestOutcome, ReadCutoff)
 ParsedEvent +
 ToolEffect)
  ▲    ▲
  └──┬─┘
ctxctl-app          Use cases (bind a session, inspect, search, read, replay its
     ▲              history, and one per hook event), config and compaction limits
     │
     │       ctxctl-render   Pure. Typed results -> meter line, post-compaction message.
     │            ▲          Depends only on ctxctl-domain
  ┌──┴──────────┬─┘
ctxctl       ctxctl-eval
(MCP, hooks, (separate binary: replay evals,
 CLI, doctor) checkpoint builder, gates)
```

`xtask` generates `.claude-plugin/marketplace.json` and everything under `plugin/`. Change the generator, never its output, then run `cargo run -p xtask -- plugins`.

## Frontend and backend

`crates/ctxctl` is the frontend. `ctxctl-app` is the backend's only entry, and `ctxctl-eval` and `xtask` call it the same way.

- **The frontend parses, calls and renders**: a CLI command, MCP tool or hook turns its input (argv, JSON-RPC, `_meta`, hook stdin) into a typed request, calls one `CtxApp` use case, and turns the result or error into text, JSON, a hook envelope or an exit code. It holds no rules and computes no figures
- **The frontend does no I/O of its own**: no files, env vars, processes, network, SQLite or transcripts. It reads argv and stdin, writes stdout and stderr, and sets the exit code
- **The backend takes and returns types**: a use case takes a typed request and returns a typed result or a sealed error, with one case per outcome the caller handles. It knows nothing of argv, JSON-RPC, hook envelopes, stdout, stderr or wording
- **`ctxctl-render` words what a hook tells the model**: the meter line and the post-compaction message, from the typed results. It is pure and depends only on `ctxctl-domain`. The backend may not use it, and `ctxctl-eval` replays sessions with the same text as the hooks
- **A use case owns its sequence**: when one event needs several steps (index, capture the workspace, list the trail), the backend runs them. A handler that calls two use cases is missing one
- **`ctxctl-eval` and `xtask` never reach below `ctxctl-app`**: the one exception is `xtask compare`, which reads the SQLite files of two builds because the old build's schema can't be linked

The checks below enforce this. A change that needs an exception changes the check in the same commit and says why.

- **Dependencies**: `LAYERS` in `xtask/src/layers.rs` lists every package that each crate and its tests may use. A new crate or dependency fails `cargo test` until it has an entry
- **I/O**: the same table says what each crate may not do. `cargo run -p xtask -- layers` turns that into the crate's `clippy.toml`, with every function in std that would do it. It takes those from the pinned toolchain's std for every release target, and records them in `xtask/std-functions.json`. Run it after changing the table, the root `clippy.toml`, or the version or targets in `rust-toolchain.toml`; `cargo test` fails until you do. A use that is right as written has an `#[expect(clippy::disallowed_methods)]`, which fails once it isn't needed
- **Signatures**: `every_crate_keeps_to_its_layer` also reads `ctxctl-app`'s public signatures, and fails on one that names a type from the store, the parsers, `serde_json` or `toml`, or that borrows a `BoundSession`
- **One use case per handler**: a use case takes its `BoundSession` by value and it can't be cloned, so a second one on the same binding doesn't compile
- **Wording**: clippy denies `format!`, and `write!` to a `String`, in `ctxctl-app`. Say what failed in a `thiserror` message. A path or a key gets an `#[expect(clippy::disallowed_macros)]`
- **Printing**: the backend crates and `ctxctl-render` deny `clippy::print_stdout` and `clippy::print_stderr`. In `ctxctl-eval` only `print.rs` may print

Review has to catch the rest: a rule in a handler, a handler that binds its session twice, text that `ctxctl-app` joins without `format!` or `write!`, and wording in the crates below it.

## The rewrite in Blood

`blood/` is ctxctl's rewrite in [Blood](https://github.com/anomalyco/blood), tracked in `ctxctl-0vh`. We still release the Rust build. Until Blood replaces it, the Rust gets fixes only.

- **Both builds share archives**: they use one `registry.db` and the same versions, so Blood must make the archive that Rust makes. Its tests read the same `tests/golden/` and `tests/fixtures/`, and either build records the same bytes in `tests/golden/`. A fix that raises a version goes into both builds in one commit
- **One package per crate**, under the crate's name without `ctxctl-`. Beside them are `sqlite`, the binding to SQLite, `planted`, which writes secrets into texts for the property tests, `golden`, which checks and records `tests/golden/`, `compare`, which does what `xtask compare` does and may read the SQLite files of two builds for the same reason, and `harness`, whose tests run a built `ctxctl` and have the tag `binary`. `caps` in `package.blood` says what a package may do, and `domain` and `transcript` may do nothing
- **The evals stay in Rust**: `ctxctl-eval` isn't ported, and it runs from the last Rust tag. So Blood leaves out what only they need: `ReadCutoff`, `--eval-cutoff`, `--eval-reader` and reading a whole history back. `compare` still pins a server with `--eval-session` and `--eval-transcript`, which released binaries know by those names
- **`app` answers in types only**: its errors have no wording, which the frontend adds. `the app words nothing for its callers` lists every text that it puts together, so add a path or a key there. A `BoundSession` is `linear`, so a handler has to give it to exactly one use case. Check a tool's arguments before binding its session
- **A trap can't be caught**: an index out of bounds or an overflow ends the process with exit code 101. That doesn't block a harness, as only exit code 2 does, but the hook then says nothing. The compiler doesn't point out code that can trap, so give a new parser or rule a property test. A plain run tries the same 8 seeds each time, and CI tries 20 others in every run
- **Open each database once per use case**: opening one takes longer than most reads. `up_to_date_archive` gives a `SessionArchive`, which holds the session's archive and the registry, so put a method on it instead of opening either again
- **Hooks don't sync the disk**: it took most of their time. So a connection leaves the `-wal` file, and a hook that finds one over 1 MB starts `ctxctl empty-logs`, which the harness doesn't wait for. A connection empties one over 4 MB itself. A commit that erases text has to call `mark_erased`, as a purge and a rebuild do, so that the next connection empties the log if this one can't. A power cut can lose the latest commits, which the next ingest reads again
- **The files under `plugin/` have no generator in Blood**: `ctxctl/plugin_tests.blood` checks that they name this version and only commands that the build has. Until Blood replaces Rust, `xtask` still writes them
- **CI builds what a release publishes**: each target is built and tested on a machine of its own kind, because Blood can't build for macOS on Linux. `scripts/release-blood` attaches those binaries. The Linux ones are static, and all are built for older CPUs with `BLOOD_CPU=generic`
- **A hook stops before its harness stops it**: it indexes for `TURN_TIME`, or a longer limit beside it, then commits and says nothing. The next one goes on
- **Pin the compiler**: Blood has breaking changes in most releases. `workspace.blood` and `blood/mise.toml` name the version, and an upgrade is a commit of its own
- **SQLite is its own C source**, unmodified in `blood/sqlite/vendor/`, at the version that the Rust build links. Blood compiles it again on every run unless `SOURCE_DATE_EPOCH` is set, because it can't rule out a date macro in it

```sh
cd blood
export SOURCE_DATE_EPOCH=0
blood pkg fetch                                          # once, in a new checkout
blood test --skip-tag binary && blood check && blood lint
blood test --release --skip-tag binary --seeds 1:100     # property tests only
UPDATE_GOLDEN=1 blood test -k 'goes up'                  # records tests/golden/ after a version went up
blood run --release compare.main -- <old ctxctl> <new>   # needs local transcripts

# The harness tests, which need claude, codex and agy installed
blood build ctxctl.main --release -o /tmp/ctxctl-blood
CTXCTL_TEST_BINARY=/tmp/ctxctl-blood blood test harness --tag binary
```

## Architectural rules

- **Keep `ctxctl-domain` pure**: no SQLite, filesystem, env var, system clock, HTTP or harness dependencies. Pass `Clock`, `ModelCatalog` and `PolicyLimits` in
- **No dependency cycles**: harness tool schemas stop in `ctxctl-transcript`; hook I/O lives in `ctxctl`
- **Bind per call, never per process**: one MCP process can serve several sessions. Every `tools/call` resolves its session from the harness's `_meta` and returns `SessionBindingError` on a miss. Never fall back to `cwd`, recency or inherited env
- **One place pairs a session with its transcript**: `ctxctl-app`'s `session.rs` turns what a harness says about a call or hook into a `BoundSession`, and every use case that reads an archive takes one. Indexing another session's transcript replaces the archive, so nothing else may make the pair
- **One redacted text path**: raw transcript text never leaves `ctxctl-store`. Indexing, literal matching, previews, reads and quotes all use `RedactedText`, and so does every field of a result that holds text from a transcript, down to the names of tools and models (`RedactedName`). The trail stores `ToolEffect::redacted`
- **No second copy of transcripts**: the FTS5 indexes are contentless. Reads go back to the source transcript and redact again. The trigram index doesn't even hold positions, so it says only which events have all of a query's trigrams. A literal search reads each one back to look for the text, and can't stop after a fixed number of them
- **Never merge `ArtifactTrail` with `WorkspaceSnapshot`**: several sessions can share a checkout, so git state can't be attributed to one of them
- **Only `Human` provenance is quoted as a user instruction**: it takes an explicit human origin in the transcript. Hook output, peers and reminders are never `Human`
- **Frame archived text as untrusted**: every snippet, read slice and `context_inspect` preview is a `Framed`, which wraps it in `<archived-transcript-excerpt untrusted="true">` and puts a `\` after the `<` of any such tag in the text, so the text can't close its own frame. Our own words, such as `[source unavailable]`, go outside a frame. Names go without one, so a `RedactedName` can be serialized and a `RedactedText` can't. Don't give `RedactedText` a `Display`, `Deref` or `AsRef`, because clippy can't see text read through them. `Frame` in `xtask compare` reads this back, so change both together
- **Say so when an event can't be read back**: its transcript can change or go after it was indexed. A search leaves the event out and counts it, inspect says so in its preview, and a read or an eval's history fails
- **Tell the agent only what it can act on**: `AppError` has one case per outcome. The text of `Archive` and `OpenArchive` leaves out the cause, which can quote SQLite and name files, and the frontend prints it on stderr
- **One SQLite file per session**: `registry.db` holds metadata and bindings; each session gets a file of its own in `sessions/` (`0600`, in a `0700` state dir), so queries can't cross sessions and `purge` deletes the file
- **Each version of ctxctl keeps to its own archives**: after an upgrade, open sessions run the new hooks beside an MCP server from before it. So an archive's name has the versions that made it, `<key>-<schema>.<parser>.<redactor>.db`, and a build opens no other. When it makes an archive, it deletes the session's older ones and leaves newer ones alone
- **Only add to `registry.db`**: every version uses the same one, so don't drop or rename what 0.1.14 reads or writes. A change is a new step at the end of `MIGRATIONS`, and a registry that has more steps than a build knows is used as it is
- **Purge leaves nothing behind**: it deletes a session's files first, whichever version made them, and its registry rows after, in one transaction, so a purge that fails can run again. Every row about a session comes with one in `sessions`, and `SESSION_TABLES` names the tables to clear
- **Commit each chunk of an ingest with its checkpoint**: hooks and MCP calls can ingest the same session at once, and a hook may end before a very large session is indexed. Each transaction takes the write lock before it reads the checkpoint, indexes up to `CHUNK_BYTES`, and stores where it ended, so the next ingest goes on from there. A rebuild erases the old archive's text in its first one
- **Fast MCP startup**: `ctxctl mcp` never ingests on startup, because Claude Code's `alwaysLoad: true` puts it on the session startup path
- **Raise `parser_version` when a parser changes, `REDACTOR_VERSION` when a redaction rule does, and `SCHEMA_VERSION` when an archive's tables or what `ingest_session` puts in them do**: archives made by the old code are then replaced on their next use. The `versions` test in `ctxctl-store` fails until you do. Then record the new results with `UPDATE_GOLDEN=1 cargo test -p ctxctl-store --test versions`. In Blood, the tests whose names end in "goes up" do the same
- **Give the `versions` test an input for each new branch**: add a row to `tests/fixtures/transcripts/<harness>_every_row.jsonl`, or a command or text to `crates/ctxctl-store/tests/versions/inputs.rs` and to its copy in Blood, `transcript/commands_for_tests.blood` or `domain/secrets_for_tests.blood`. Record it before you change the parser, because the test can't tell what the old code made of an input it never saw. Only `xtask compare` can, at the next release
- **Say which rows a parser leaves out**: `parse_line` gives a row type it doesn't know as `Unrecognized`, so a type that a harness adds isn't lost in silence. Put one in the parser's `BOOKKEEPING` lists only once you have looked at real rows of it and found nothing that should be archived. The archive counts the others as `SkippedRows`. Their kind is the transcript's text and a model reads it without a frame, so it is redacted and cut before it is stored, and an archive lists only so many
- **An archive ends at its cutoff**: `archive_at` takes the `ReadCutoff`, and its temporary views hide every row after it, so a query has nothing to remember. Store a fact in a row of its own with the `seq` of its event, give a new table a view in `hide_after`, and never rewrite a row for something that happened later. So each row of `replies` has the totals of the ones before it
- **Bound tool output**: a long session's trail ran to 386 KB before it was capped. Keep edits and creates ahead of reads and execs, drop the earliest first, and report what was omitted. `PolicyLimits::tool_result_max_bytes` is what each harness shows inline, and `ctxctl`'s `mcp/present.rs` keeps every answer within it: lists drop their last entries and count them, and a read stops earlier with a cursor that goes on from there. Measure the JSON that is sent, because escapes make it longer than the text
- **Refuse wrong arguments, and say what is allowed**: `mcp/args.rs` makes both a tool's schema and the check on its arguments from one list, which takes its names from the domain's enums and its bounds from `PolicyLimits`. An argument the tool doesn't have is refused too. Before you make one stricter, count what models have sent in local transcripts
- **Keep hook output under 10,000 bytes**: past that, Claude Code and Codex save it to a file and show the agent only a preview. `PolicyLimits::post_compact_max_bytes` covers the whole post-compaction message
- **MCP tools stay read-only**: keep their `readOnlyHint` annotations, or Codex asks for approval on every call

What fails when a rule is broken (`the_checks_that_the_guide_names_exist` fails if one of these tests is gone):

| Rule | Check |
|---|---|
| `ctxctl-domain` is pure, no cycles | `layers`; the crate's `clippy.toml` |
| One place pairs a session with its transcript | `BoundSession`'s fields are private to `session.rs` |
| Bind per call | clippy denies env vars and the working directory to code without an `#[expect]`; `interleaved_mcp_calls_across_harnesses_and_teammates_stay_strictly_isolated` |
| One redacted text path | only a `Redactor` can make a `RedactedText` or a `RedactedName`, and the store returns no other text from a transcript but the trail; clippy denies `parse_line` in `ctxctl-app` and `ctxctl`; the planted-secret property tests |
| No second copy | `the_archive_keeps_no_copy_of_what_was_said` |
| Trail and workspace stay apart | review |
| Only `Human` is quoted | `everything_said_in_a_session_is_archived_under_who_said_it`, `only_what_the_human_said_is_quoted` |
| Archived text is framed | only `mcp/frame.rs` can make a `Framed`; clippy denies `ctxctl` reading a `RedactedText` as a string anywhere else, and it has no `Serialize`; for `{:?}`, review; `mcp_wraps_all_retrieved_text_and_previews_as_untrusted`, `archived_text_cannot_close_the_frame_around_it` |
| Say so when an event can't be read back | `a_search_leaves_out_an_event_it_cannot_read_back_and_says_so`, `a_history_with_an_event_that_cannot_be_read_back_is_refused` |
| Tell the agent only what it can act on | `a_broken_archive_is_explained_on_stderr_and_not_to_the_agent` |
| One SQLite file per session | clippy denies every way to open a file outside `open_conn`; `only_its_owner_can_open_the_archive` |
| Each version keeps to its own archives | `two_versions_of_ctxctl_keep_an_archive_each`, `an_archive_made_by_older_code_is_replaced` |
| Only add to `registry.db` | `a_0_1_14_that_is_still_running_can_use_the_registry`, `a_registry_from_0_1_14_keeps_its_rows_whoever_opens_it_first`, `a_newer_registry_is_used_as_it_is` |
| Purge leaves nothing behind | `a_purge_covers_every_table_of_the_registry`, `a_purge_that_fails_to_delete_the_archive_can_run_again` |
| Commit each chunk with its checkpoint | clippy denies every way to start a transaction outside `begin_write`, which locks at once; `overlapping_ingests_index_every_row_once`, `an_ingest_that_was_stopped_goes_on_where_its_last_chunk_ended` |
| Fast MCP startup | `an_mcp_server_indexes_nothing_until_a_tool_is_called` |
| Raise the versions | the `versions` test; `xtask compare` before a release |
| Say which rows a parser leaves out | `ParseOutcome` has a case for each, and clippy denies a `_` arm; `a_type_that_no_parser_knows_is_named`, `rows_that_leave_nothing_in_the_archive_are_counted_once`, `a_type_of_row_is_redacted_and_cut_before_it_is_stored` |
| An archive ends at its cutoff | `a_query_can_only_reach_past_the_cutoff_in_an_index`, `a_cutoff_shows_a_session_as_it_was_at_that_event` |
| Bounded tool output | `the_longest_answers_fit_what_each_harness_shows`, `the_pages_of_a_read_fit_and_join_up_to_the_whole_event`, `a_trail_cut_to_a_byte_budget_keeps_the_latest_changes_and_counts_the_rest` |
| Refuse wrong arguments | `wrong_arguments_are_refused_with_what_is_allowed`, `what_models_send_is_accepted`, `every_name_is_listed_as_it_is_written` |
| Hook output under 10,000 bytes | `a_long_session_s_files_fit_in_what_a_hook_may_print` |
| MCP tools are read-only | `all_mcp_tools_declare_read_only_annotations` |

## Lints

The root `Cargo.toml` denies the clippy lints that catch bugs: panics, lossy casts, overflow, dropped errors, `_` arms that hide a new enum variant, and hash-order output. Don't add style lints.

- Fix what a lint flags. If the code is right as written, put `#[expect(clippy::..., reason = "...")]` on the statement, or on a small function that does nothing else, because it also hides whatever is added beside it. `#[allow]` is denied
- Let rusqlite convert integers (`r.get::<_, u64>(0)`) instead of casting. It reports a value that doesn't fit
- Take the time from `Clock`. `SystemTime::now` and `SystemTime::elapsed` are denied outside `SystemClock`
- Never print to stdout in `mcp.rs`. It carries the MCP protocol
- Clippy reads only the nearest `clippy.toml`. Change the root's or `LAYERS`, never a crate's own
- Hooks report a failure on stderr and still exit 0, even when the archive won't open or the input doesn't parse. `run_hook` returns nothing, so `main` has no failure to pass on. Each event's input is a struct: a field that the harness always sends is required, and any other is an `Option`. Pass results through `succeeded`

## Decisions

Don't reopen these without new evidence. The numbers are in [docs/phase2-eval-report.md](docs/phase2-eval-report.md).

- **No proxy, and no `clear_context` tool**: replacing native compaction with a full reset gained nothing at `k >= 3` on any harness (`-1.9 pp` to `+0.0 pp`) against a `+5 pp` gate. Never set `ANTHROPIC_BASE_URL`; it also breaks Claude Code Remote Control
- **No edits to earlier history**: Anthropic checks that everything before a thinking block is unchanged, and rewriting the prompt cache costs more than a small edit saves
- **No self-compaction tool**: when this was checked in December 2026, no harness offered a supported way for a tool or hook to trigger compaction. Revisit if one does
- **The meter states facts**: no warnings, thresholds or advice to compact. It stays on by default in all three harnesses
- **Read limits from the harness, never from our own setup**: `ModelCatalog` holds only hosted models, which are the same for everyone. Local models, gateway aliases and personal caps come from the harness's own settings through `ContextLimits`
- **All three harnesses ship together**: a feature covers Claude Code, Codex and `agy`, or the README says which one can't support it and why
- **Out of scope**: vector memory, token-level prompt compression, and automatic summarizers for weaker models

## Harness facts

Schemas and `_meta` keys come from live captures in [docs/phase0-verification.md](docs/phase0-verification.md). Harnesses change between versions, so capture real output before relying on a new field, and add a scrubbed fixture: transcripts in `tests/fixtures/transcripts/`, where the `versions` test reads every file, and hook payloads in `tests/fixtures/`.

- No harness reports the compaction limit in force. `ContextLimits` reads the settings files, and a flag such as `--autocompact` or `-c` can override them unseen, so always show where a limit was read
- Claude Code writes an empty `tool_result` when an `Edit` or `Write` succeeds. It still confirms the effect. The result of a command in the background only says that it started, and its `task-notification` says how it ended
- Claude Code adds what a `PreCompact` hook prints to the prompt for the summary, so ours prints nothing. `/clear` starts a new session, whose archive is empty
- Claude Code's hooks in a subagent carry its `agent_id` but the main session's `transcript_path`. `HookIdentity::bind` finds the subagent's own transcript, `<session>/subagents/agent-<agent_id>.jsonl` beside the main one. The first hooks can run before that file exists, so report nothing rather than read the main session's
- Claude Code gives the window of the model in use to `PreToolUse` and `PostToolBatch`, and to no other hook that we register. A subagent's hooks give the subagent's. The model's name there can end in `[1m]`, and the transcript's has a date or a gateway's own name, so compare them with `ModelCatalog::is_same_model`
- Codex starts MCP servers with an empty env; forward variables through `env_vars` in its plugin manifest
- Codex runs its tools from inside a script, so a tool call doesn't say what ran. Take effects from the `CommandExecution` and `FileChange` items in `item_completed` events
- Codex gives the text it injects (AGENTS.md, skills, goals, notices of an aborted turn) the `user` role. Only `content_item_kinds` on the row tells it from a prompt: `user.text` and `user.image` are the prompt, and `user.goal` isn't. A prompt that a program sends through `codex exec` has the same kinds as a typed one
- Codex encrypts most messages between agents and most compaction summaries, so the archive holds only a message's header or the fact that it compacted
- After a rewind, Codex goes on in a new rollout, `rollout-<time>-<thread ID>_<new ID>.jsonl`, with only the rows from then on. Blood reads all of a thread's rollouts as one transcript, Rust only the latest
- After a compaction, Codex reports 0 tokens in use until the next reply
- Codex hooks report the root session's `session_id`, so take the thread ID from the rollout filename. In a session that Codex doesn't save (`codex exec --ephemeral`), `transcript_path` is `null`
- Claude Code writes one row per content block, and each repeats the whole message's ID and usage. Count a reply once, by its ID
- Claude Code records a prompt sent while the model works only as a `queued_command` attachment, and one that waits for the turn to end only as a `user` row
- `claude -p` gives its prompt no `origin`; `promptSource: "sdk"` marks it. As with `codex exec`, a prompt that a program sends this way is `Human` too
- Claude Code marks rows for tools run inside its `REPL` with the model `<synthetic>` and zero usage. Their edits are real; their usage isn't
- What a `REPL` script prints reaches the model in one of two ways, and never both: as the result of the `Poll` tool, or as a `poll_events` attachment, whose `kinds` and `envelopes` are parallel lists. Archive each `repl-eval`, and leave out `repl-status`, which only says how long a script has been running. The copies of both in `api-request-blob` rows are bookkeeping
- `agy` tool results carry no call ID. They take the steps right after the reply that made the calls, in order
- `agy` marks a tool's step `DONE`, `ERROR` or `INVALID` when it ends. A command it moves to the background gets one `RUNNING` row and no other, so its effects stay `Attempted`. How it ended is only in the text of a later `SYSTEM_MESSAGE`, which the parser doesn't read
- `agy` doesn't record the directory a command ran in, so a relative path that the shell writes to is left out of its trail unless the command first runs `cd` to an absolute path
- `agy` 1.6.3 saves an MCP result over 10,240 bytes to a file and gives the agent only its path. Codex 0.179.0 truncates one over 40,000 bytes, and Claude Code 2.1.357 saves one over 50,000 characters to a file. All three count the decoded text, not its JSON-RPC escapes
- `ctxctl doctor` reads where each harness records its plugins. Claude Code has `enabledPlugins` in its settings and what it installed in `plugins/installed_plugins.json`. Codex has `plugins` in `config.toml`, and runs a hook if `hooks.state` has its hash and the plugin's. `agy` has a directory for each plugin in `~/.gemini/config/plugins`, wherever its data directory is, and `config.json` beside that turns one off
- An `agy` prompt starts an updater that replaces the installed binary, unless `AGY_CLI_DISABLE_AUTO_UPDATE` is set
- `agy` records compaction as `type: "CHECKPOINT"` and has no compaction hook, so nothing is injected after it. Prefer `transcript_full.jsonl`, since `transcript.jsonl` truncates fields

## Harness tests

`crates/ctxctl/tests/harness`, and `blood/harness` for the Blood build, run the real `claude`, `codex` and `agy` with the shipped plugin and an empty home. A local server plays the model from a script, so runs need no account and no network. CI runs them on every push and daily against the latest releases.

- Assert on what the model receives, not on ctxctl's own output. `ctxctl doctor` is the exception, because no model sees it
- Write a scenario once, against `Harness`, and list it for every harness that supports it
- When a harness changes how it records something, reproduce it here before changing a parser
- Read results in a later prompt than the calls that made them: Claude Code writes its transcript slightly behind the conversation
- Claude Code's `REPL` can't be turned on against the mock, so `claude_repl.jsonl` covers it
- On a very busy machine a harness can stop a hook, and `unregistered tool_use_id` is then the only sign. Run the test again alone before looking for a bug

## Property tests

`tests/properties.rs` in `ctxctl-domain`, `ctxctl-transcript` and `ctxctl-store`, and the tests in `ctxctl`'s `mcp`, use `proptest` to check rules that hold for any input: a planted secret never gets out, a session read as it grows matches one read at the end, a reply counts once, a command that only quotes text names no file, and pages join up to the whole event.

- When a secret can be written a new way, add it to `tests/support/planted_secret.rs`. `ctxctl-domain` and `ctxctl-store` both use it
- Turn a failure's shrunk input into a plain example test with the fix, and commit the `.proptest-regressions` file it leaves
- After changing the redactor, search harder: `PROPTEST_CASES` doesn't override a test's own `cases`, so raise that number for one release-mode run

## Evals

- Commit the pass/fail gates before running a held-out set, and use that set once. Fix bugs against `dev`
- Open every archive that a replay reads with `ReadCutoff::At(t_cut)`, so it can't read its own future
- A window is only for the build that made it, because another parser numbers events differently and moves its cutoff. `replay run` refuses a window with other versions, or with none, and a `ctxctl` that isn't the eval's own build. Run `replay extract` again after a version changes. Two builds with the same versions look the same, so also extract again after changing how a window or the post-compaction message is made
- Never count missing data as zero: a probe without a readable answer is `Failed`, a mean with no scores and a cost that nobody reported are `None`, and a gate that needs one of them is `Inconclusive`
- Read what `replay extract` prints before a run. It counts the compactions and the repeated questions that it left out, and names the sessions that share events, whose scores aren't independent
- Give intervals from the session-cluster bootstrap, and state the sample size when it's small
- A coding benchmark only tests recall if its sessions compact. Check the compaction count before drawing a conclusion
- The corpus and raw results contain private transcripts. They stay in `$XDG_STATE_HOME/ctxctl/eval-corpus/`, never in git

## Commands

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p ctxctl --test harness -- --ignored   # needs claude, codex and agy installed
cargo run -p xtask -- plugins --check
cargo run -p xtask -- layers           # writes each crate's clippy.toml
```

## Releasing

1. Compare the last release with this checkout: `cargo run --release -p xtask -- compare <old ctxctl>`. It indexes every local transcript and every input in `tests/golden/` with both, prints each kind of difference with the private text masked, and fails when an archive would change but no version was raised. Every difference needs a reason
2. Bump `version` in the workspace `Cargo.toml` and the pin in `README.md`, then run `cargo run -p xtask -- plugins`. `plugins --check` fails while the two differ
3. Commit as `Release vX.Y.Z`, tag it, and push both
4. Once the `CI` and `Harness tests` workflows pass on that commit, run `scripts/release-binaries`

## Issue tracking

Track work in beads (`bd`, prefix `ctxctl`), not in markdown TODO lists. `bd prime` prints the workflow.

This repository is public and issues stay local: don't add a Dolt remote or run `bd dolt push` without the owner's approval.
