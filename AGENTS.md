# `ctxctl` Engineering Guide

`ctxctl` is a CLI, MCP server and plugin, written in [Blood](https://github.com/anomalyco/blood), for Claude Code, Codex and Antigravity (`agy`). It gives an agent a searchable archive of its own session, the trail of files that session touched, and a one-line context meter.

Read [GLOSSARY.md](GLOSSARY.md) before introducing or renaming a domain concept, and update it when terms change. `CLAUDE.md` is a symlink to this file. Codex reads only the first 32 KiB of it.

## Packages

The code is in `blood/`, one directory per package. `deps` and `caps` in each `package.blood` say which packages it may use and what I/O it may do, and the compiler refuses the rest:

```text
domain          Pure types, Provenance, ArtifactTrail fold, redaction, limits,
  ▲  ▲          model catalog. No I/O
  │  │
  │  transcript  Pure. Harness JSONL -> ParsedEvent + ToolEffect
  │  ▲
  │  │   sqlite  SQLite's C source and the binding to it
  │  │   ▲
  │  store       registry.db + a file per session, transcript -> RedactedText,
  │  ▲           contentless word+trigram FTS5, IngestOutcome
  │  │
  │  app         Use cases (bind a session, inspect, search, read, one per hook
  │  ▲           event), config and compaction limits
  │  │
render  │        Pure. Typed results -> meter line, post-compaction message
  ▲  │  │
  └──┴─ctxctl    MCP, hooks, CLI, doctor
```

Beside them are `compare`, which indexes local transcripts with two builds and reports what differs, `golden`, which checks and records `tests/golden/`, `planted`, which writes secrets into texts for the property tests, and `harness`, whose tests run a built `ctxctl` and have the tag `binary`.

## Frontend and backend

`ctxctl` is the frontend. `app` is the backend's only entry, and `compare` calls it the same way.

- **The frontend parses, calls and renders**: a CLI command, MCP tool or hook turns its input (argv, JSON-RPC, `_meta`, hook stdin) into a typed request, calls one `CtxApp` use case, and turns the result or error into text, JSON, a hook envelope or an exit code. It holds no rules and computes no figures
- **The frontend does no I/O of its own**: no files, env vars, processes, network, SQLite or transcripts. It reads argv and stdin, writes stdout and stderr, and sets the exit code
- **The backend takes and returns types**: a use case takes a typed request and returns a typed result or a sealed error, with one case per outcome the caller handles. It knows nothing of argv, JSON-RPC, hook envelopes, stdout, stderr or wording
- **`render` words what a hook tells the model**: the meter line and the post-compaction message, from the typed results. It is pure, and the backend may not use it
- **A use case owns its sequence**: when one event needs several steps (index, capture the workspace, list the trail), the backend runs them. A handler that calls two use cases is missing one
- **`compare` never reaches below `app`**, but for one exception: it reads the SQLite files of two builds, because the old build's schema can't be linked

These checks enforce it. A change that needs an exception changes the check in the same commit and says why.

- **Dependencies and I/O**: `deps` and `caps`. `domain`, `transcript` and `render` may do nothing, and no package below `ctxctl` may print
- **I/O inside a package**: `caps` covers all of a package, and `main` has to give `ctxctl` everything. So `kept` in `ctxctl/layers_tests.blood` lists the code that only some files may have, such as opening a database or reading an env var
- **Signatures**: another test there fails if what `app` shows its callers names a type from the store, the parsers, `std.json` or `toml`
- **One use case per handler**: a `BoundSession` is `linear`, so a handler has to give it to exactly one use case. Check a tool's arguments before binding its session
- **Wording**: `app`'s errors have no text. `the app words nothing for its callers` lists every text that it puts together, so add a path or a key there

Review has to catch the rest: a rule in a handler, a handler that binds its session twice, text that `app` joins without `$`, and wording in the packages below it.

## Blood

- **Pin the compiler**: Blood has breaking changes in most releases. `workspace.blood` and `blood/mise.toml` name the version, and an upgrade is a commit of its own. Read the release notes of every version in between
- **A trap can't be caught**: an index out of bounds or an overflow ends the process with exit code 101. That doesn't block a harness, as only exit code 2 does, but the hook then says nothing. The compiler doesn't point out code that can trap, so give a new parser or rule a property test
- **SQLite is its own C source**, unmodified in `blood/sqlite/vendor/`. Blood compiles it again on every run unless `SOURCE_DATE_EPOCH` is set, because it can't rule out a date macro in it
- **CI builds what a release publishes**: each target is built and tested on a machine of its own kind, because Blood can't build for macOS on Linux. The Linux binaries are static, and all are built for older CPUs with `BLOOD_CPU=generic`
- **Lints**: `blood lint` has to pass. Don't add style lints

## Architectural rules

- **Keep `domain` pure**: no SQLite, filesystem, env var, clock, HTTP or harness dependencies
- **No dependency cycles**: harness tool schemas stop in `transcript`; hook I/O lives in `ctxctl`
- **Bind per call, never per process**: one MCP process can serve several sessions. Every `tools/call` resolves its session from the harness's `_meta` and is refused with `UnregisteredToolCall` or another sealed error on a miss. Never fall back to `cwd`, recency or inherited env
- **One place pairs a session with its transcript**: `app/session.blood` turns what a harness says about a call or hook into a `BoundSession`, and every use case that reads an archive takes one. Indexing another session's transcript replaces the archive, so nothing else may make the pair
- **One redacted text path**: raw transcript text never leaves `store`. Indexing, literal matching, previews, reads and quotes all use `RedactedText`, and so does every field of a result that holds text from a transcript, down to the names of tools and models (`RedactedName`). The trail stores redacted effects
- **No second copy of transcripts**: the FTS5 indexes are contentless. Reads go back to the source transcript and redact again. The trigram index doesn't even hold positions, so it says only which events have all of a query's trigrams. A literal search reads each one back to look for the text, and can't stop after a fixed number of them
- **Never merge `ArtifactTrail` with `WorkspaceSnapshot`**: several sessions can share a checkout, so git state can't be attributed to one of them
- **Only `Human` provenance is quoted as a user instruction**: it takes an explicit human origin in the transcript. Hook output, peers and reminders are never `Human`
- **Frame archived text as untrusted**: every snippet, read slice and `context_inspect` preview is a `Framed`, which wraps it in `<archived-transcript-excerpt untrusted="true">` and puts a `\` after the `<` of any such tag in the text, so the text can't close its own frame. Our own words, such as `[source unavailable]`, go outside a frame. Names go without one, so a `RedactedName` can be encoded as JSON and a `RedactedText` can't. Don't give `RedactedText` a `std.Json` or a `Show`. `compare` takes the frame off again, so change both together
- **Say so when an event can't be read back**: its transcript can change or go after it was indexed. A search leaves the event out and counts it, inspect says so in its preview, and a read fails
- **Tell the agent only what it can act on**: an error has one case per outcome. The agent hears that the archive is busy or broken, and the frontend prints the cause of an `ArchiveError` on stderr, because it can quote SQLite and name files
- **One SQLite file per session**: `registry.db` holds metadata and bindings; each session gets a file of its own in `sessions/` (`0600`, in a `0700` state dir), so queries can't cross sessions and `purge` deletes the file
- **Each version of ctxctl keeps to its own archives**: after an upgrade, open sessions run the new hooks beside an MCP server from before it. So an archive's name has the versions that made it, `<key>-<schema>.<parser>.<redactor>.db`, and a build opens no other. When it makes an archive, it deletes the session's older ones and leaves newer ones alone
- **Only add to `registry.db`**: every version uses the same one, so don't drop or rename what 0.1.14 reads or writes. A change is a new step at the end of `MIGRATIONS`, and a registry that has more steps than a build knows is used as it is
- **Purge leaves nothing behind**: it deletes a session's files first, whichever version made them, and its registry rows after, in one transaction, so a purge that fails can run again. Every row about a session comes with one in `sessions`, and `SESSION_TABLES` names the tables to clear
- **Open each database once per use case**: opening one takes longer than most reads. `up_to_date_archive` gives a `SessionArchive`, which holds the session's archive and the registry, so put a method on it instead of opening either again
- **Hooks don't sync the disk**: it took most of their time. So a connection leaves the `-wal` file, and a hook that finds one over 1 MB starts `ctxctl empty-logs`, which the harness doesn't wait for. A connection empties one over 4 MB itself. A commit that erases text has to call `mark_erased`, as a purge and a rebuild do, so that the next connection empties the log if this one can't. A power cut can lose the latest commits, which the next ingest reads again
- **A hook stops before its harness stops it**: it indexes for `TURN_TIME`, or a longer limit beside it, then commits and says nothing. The next one goes on
- **Commit each chunk of an ingest with its checkpoint**: hooks and MCP calls can ingest the same session at once, and a hook may end before a very large session is indexed. Each transaction takes the write lock before it reads the checkpoint, indexes up to `CHUNK_BYTES`, and stores where it ended, so the next ingest goes on from there. A rebuild erases the old archive's text in its first one
- **Fast MCP startup**: `ctxctl mcp` never ingests on startup, because Claude Code's `alwaysLoad: true` puts it on the session startup path
- **Raise `parser_version` when a parser changes, `REDACTOR_VERSION` when a redaction rule does, and `SCHEMA_VERSION` when an archive's tables or what an ingest puts in them do**: archives made by the old code are then replaced on their next use. The tests whose names end in "goes up" fail until you do. Then record the new results with `UPDATE_GOLDEN=1 blood test -k 'goes up'`
- **Give those tests an input for each new branch**: add a row to `tests/fixtures/transcripts/<harness>_every_row.jsonl`, a command to `transcript/commands_for_tests.blood`, or a text to `domain/secrets_for_tests.blood`. Record it before you change the parser, because the test can't tell what the old code made of an input it never saw. Only `compare` can, at the next release
- **Say which rows a parser leaves out**: `Parser.read` gives a row type it doesn't know as `Unrecognized`, so a type that a harness adds isn't lost in silence. Put one in the parser's `BOOKKEEPING` lists only once you have looked at real rows of it and found nothing that should be archived. The archive counts the others as `SkippedRows`. Their kind is the transcript's text and a model reads it without a frame, so it is redacted and cut before it is stored, and an archive lists only so many
- **Never rewrite a row for something that happened later**: store a fact in a row of its own with the `seq` of its event. So each row of `replies` has the totals of the ones before it
- **Bound tool output**: a long session's trail ran to 386 KB before it was capped. Keep edits and creates ahead of reads and execs, drop the earliest first, and report what was omitted. `tool_result_max_bytes` is what each harness shows inline, and `ctxctl/answers.blood` keeps every answer within it: lists drop their last entries and count them, and a read stops earlier with a cursor that goes on from there. Measure the JSON that is sent, because escapes make it longer than the text
- **Refuse wrong arguments, and say what is allowed**: `ctxctl/tools.blood` makes both a tool's schema and the check on its arguments from one list, which takes its names from the domain's enums and its bounds from `domain/limits.blood`. An argument the tool doesn't have is refused too. Before you make one stricter, count what models have sent in local transcripts
- **Keep hook output under 10,000 bytes**: past that, Claude Code and Codex save it to a file and show the agent only a preview. `PostCompactLimits` covers the whole post-compaction message
- **MCP tools stay read-only**: keep their `readOnlyHint` annotations, or Codex asks for approval on every call

What fails when a rule is broken (`the checks that the guide names exist` fails if one of these tests is gone):

| Rule | Check |
|---|---|
| `domain` is pure, no cycles | `caps` and `deps` in `package.blood` |
| Each layer does its own I/O | `each layer leaves to the others what is theirs`, `the app names no type from below it in what its callers see` |
| One place pairs a session with its transcript | `BoundSession`'s fields are private to `app` |
| Bind per call | `interleaved MCP calls across harnesses and teammates stay strictly isolated`, `a call without a session of its own is refused` |
| One redacted text path | only `redact` and `redact_name` make a `RedactedText` or a `RedactedName` from raw text, and only `store` may make a `Parser`; `a secret is hidden however it is written`, `a secret in a session never reaches the archive or the agent` |
| No second copy | `the archive keeps no copy of what was said, nor of what a rebuild left out` |
| Trail and workspace stay apart | review |
| Only `Human` is quoted | `Claude: only the prompt is archived as human`, `Codex: only the prompt is archived as human`, `Agy: only the prompt is archived as human` |
| Archived text is framed | only `ctxctl/frame.blood` can make a `Framed`; `all retrieved text and previews are framed as untrusted`, `archived text can't close the frame around it`; for `RedactedText.as_str` anywhere else in `ctxctl`, review |
| Say so when an event can't be read back | `a search leaves out an event it can't read back and says so`, `an event that can't be read back says so` |
| Tell the agent only what it can act on | `a broken archive is explained on stderr and not to the agent` |
| One SQLite file per session | `each layer leaves to the others what is theirs`, `only its owner can open the archive, even after others could` |
| Each version keeps to its own archives | `two versions of ctxctl keep an archive each`, `an archive made by older code is replaced` |
| Only add to `registry.db` | `a 0.1.14 that is still running can use the registry`, `a registry from 0.1.14 keeps its rows whoever opens it first`, `a newer registry is used as it is` |
| Purge leaves nothing behind | `a purge covers every table of the registry`, `a purge that fails to delete the archive can run again` |
| Erased text leaves the log | `text that a commit erased leaves the files as soon as no connection is in the way` |
| Commit each chunk with its checkpoint | only `begin_write` starts a transaction, and it locks at once; `overlapping ingests index every row once`, `an ingest that was stopped goes on where its last chunk ended` |
| A hook stops before its harness stops it | `a hook stops indexing before its harness stops it` |
| Hooks never fail the harness | `a hook says on stderr what it can't use and lets the harness carry on`, `an archive that won't open fails a command but not a hook` |
| Fast MCP startup | `an MCP server indexes nothing until a tool is called` |
| Raise the versions | the "goes up" tests; `compare` before a release |
| Say which rows a parser leaves out | `ParseOutcome` has a case for each; `a summary counts the rows that left nothing and fits what each harness shows`, `an archive lists only so many types of row that no parser knows` |
| Bounded tool output | `the longest answers fit what each harness shows`, `the pages of a read fit and join up to the whole event`, `a trail cut to a byte budget keeps the latest changes and counts the rest` |
| Refuse wrong arguments | `wrong arguments are refused with what is allowed`, `what models send is accepted`, `a tool takes what its schema allows and nothing else` |
| Hook output under 10,000 bytes | `a long session's files fit in what a hook may print` |
| MCP tools are read-only | `the tools say that they only read` |
| The plugin fits the build | `everything that a release publishes has the version of this build`, `every command in the plugin is one that this build has` |

## Hooks and stdout

- Hooks report a failure on stderr and still exit 0, even when the archive won't open or the input doesn't parse. Each event's input is a struct: a field that the harness always sends is `Required`, and any other is an `Option`
- Never print to stdout in `mcp.blood`. It carries the MCP protocol

## Decisions

Don't reopen these without new evidence. The numbers are in [docs/phase2-eval-report.md](docs/phase2-eval-report.md).

- **No proxy, and no `clear_context` tool**: replacing native compaction with a full reset gained nothing at `k >= 3` on any harness (`-1.9 pp` to `+0.0 pp`) against a `+5 pp` gate. Never set `ANTHROPIC_BASE_URL`; it also breaks Claude Code Remote Control
- **No edits to earlier history**: Anthropic checks that everything before a thinking block is unchanged, and rewriting the prompt cache costs more than a small edit saves
- **No self-compaction tool**: when this was checked in December 2026, no harness offered a supported way for a tool or hook to trigger compaction. Revisit if one does
- **The meter states facts**: no warnings, thresholds or advice to compact. It stays on by default in all three harnesses
- **Read limits from the harness, never from our own setup**: `domain/models.blood` holds only hosted models, which are the same for everyone. Local models, gateway aliases and personal caps come from the harness's own settings through `ContextLimits`
- **All three harnesses ship together**: a feature covers Claude Code, Codex and `agy`, or the README says which one can't support it and why
- **Out of scope**: vector memory, token-level prompt compression, and automatic summarizers for weaker models

## Harness facts

Schemas and `_meta` keys come from live captures in [docs/phase0-verification.md](docs/phase0-verification.md). Harnesses change between versions, so capture real output before relying on a new field, and add a scrubbed fixture: transcripts in `tests/fixtures/transcripts/`, where the "goes up" tests read every file, and hook payloads in `tests/fixtures/`.

- No harness reports the compaction limit in force. `ContextLimits` reads the settings files, and a flag such as `--autocompact` or `-c` can override them unseen, so always show where a limit was read
- Claude Code writes an empty `tool_result` when an `Edit` or `Write` succeeds. It still confirms the effect. The result of a command in the background only says that it started, and its `task-notification` says how it ended
- Claude Code adds what a `PreCompact` hook prints to the prompt for the summary, so ours prints nothing. `/clear` starts a new session, whose archive is empty
- Claude Code's hooks in a subagent carry its `agent_id` but the main session's `transcript_path`. `CtxApp.bind_hook` finds the subagent's own transcript, `<session>/subagents/agent-<agent_id>.jsonl` beside the main one. The first hooks can run before that file exists, so report nothing rather than read the main session's
- Claude Code keeps a second transcript of a Remote Control session and its subagents, `<id>/remote-control/<id>.jsonl`, and names it in their hooks. After a restart that one starts just before the last compaction. It writes each row to the usual `<id>.jsonl` too, so `whole_transcript` reads that
- Claude Code gives the window of the model in use to `PreToolUse` and `PostToolBatch`, and to no other hook that we register. A subagent's hooks give the subagent's. The model's name there can end in `[1m]`, and the transcript's has a date or a gateway's own name, so compare them with `is_same_model`
- Codex starts MCP servers with an empty env; forward variables through `env_vars` in its plugin manifest
- Codex runs its tools from inside a script, so a tool call doesn't say what ran. Take effects from the `CommandExecution` and `FileChange` items in `item_completed` events
- Codex gives the text it injects (AGENTS.md, skills, goals, notices of an aborted turn) the `user` role. Only `content_item_kinds` on the row tells it from a prompt: `user.text` and `user.image` are the prompt, and `user.goal` isn't. A prompt that a program sends through `codex exec` has the same kinds as a typed one
- Codex encrypts most messages between agents and most compaction summaries, so the archive holds only a message's header or the fact that it compacted
- After a rewind, Codex goes on in a new rollout, `rollout-<time>-<thread ID>_<new ID>.jsonl`, with only the rows from then on. ctxctl reads all of a thread's rollouts as one transcript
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

`blood/harness` runs the real `claude`, `codex` and `agy` with the shipped plugin and an empty home. A local server plays the model from a script, so runs need no account and no network. CI runs them on every push and daily against the latest releases.

- Assert on what the model receives, not on ctxctl's own output. `ctxctl doctor` is the exception, because no model sees it
- Write a scenario once, against `Harness`, and list it for every harness that supports it
- When a harness changes how it records something, reproduce it here before changing a parser
- Read results in a later prompt than the calls that made them: Claude Code writes its transcript slightly behind the conversation
- Claude Code's `REPL` can't be turned on against the mock, so `claude_repl.jsonl` covers it
- On a very busy machine a harness can stop a hook, and `unregistered tool_use_id` is then the only sign. Run the test again alone before looking for a bug

## Property tests

A test that takes a `seed` checks a rule that holds for any input: a planted secret never gets out, a session read as it grows matches one read at the end, a reply counts once, a command that only quotes text names no file, no row makes a parser trap, and pages join up to the whole event. A plain run tries the same 8 seeds each time, and CI tries 20 others in every run.

- When a secret can be written a new way, add it to `planted`. The tests of `domain` and `store` both use it
- Turn a failure's input into a plain example test with the fix
- After changing the redactor or a parser, search harder: `--seeds 1:2000`

## Evals

`ctxctl-eval`, which ran the evals in [docs/phase2-eval-report.md](docs/phase2-eval-report.md), is Rust code. It was deleted with the rest of the Rust build after `v0.1.19`, so run it from that tag, whose guide has its rules. It only replays archives that the `ctxctl` of that tag made.

- The corpus and raw results contain private transcripts. They stay in `$XDG_STATE_HOME/ctxctl/eval-corpus/`, never in git
- A coding benchmark only tests recall if its sessions compact. Check the compaction count before drawing a conclusion

## Commands

Run them in `blood/`:

```sh
export SOURCE_DATE_EPOCH=0
blood pkg fetch                                          # once, in a new checkout
blood test --skip-tag binary && blood check && blood lint
blood test --release --skip-tag binary --seeds 1:100     # property tests only
UPDATE_GOLDEN=1 blood test -k 'goes up'                  # records tests/golden/ after a version went up
blood run --release compare.main -- <old ctxctl> <new>   # needs local transcripts

# The harness tests, which need claude, codex and agy installed
blood build ctxctl.main --release -o /tmp/ctxctl
CTXCTL_TEST_BINARY=/tmp/ctxctl blood test harness --tag binary
```

## Releasing

1. Compare the last release with a build of this checkout: `blood run --release compare.main -- <old ctxctl> <new>`. It indexes every local transcript and every input in `tests/golden/` with both, prints each kind of difference with the private text masked, and fails when an archive would change but no version was raised. Every difference needs a reason
2. Change the version in `blood/ctxctl/main.blood`, `README.md`, `.claude-plugin/marketplace.json` and the three `plugin.json` files under `plugin/`. `everything that a release publishes has the version of this build` fails while they differ
3. Commit as `Release vX.Y.Z`, tag it, and push both
4. Once CI passes on that commit, run `scripts/release`

## Issue tracking

Track work in beads (`bd`, prefix `ctxctl`), not in markdown TODO lists. `bd prime` prints the workflow.

This repository is public and issues stay local: don't add a Dolt remote or run `bd dolt push` without the owner's approval.
