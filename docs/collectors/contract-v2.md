# Collector ingestion contract, version 2

Collectors write one UTF-8 JSON object per line. The `apply` command validates
the entire input stream before opening the database for writes; the optional
hub accepts the same records. New built-in producers emit version 2:

```json
{"contract":"codex-sessions-viewer.ingest","version":2,"kind":"source_status","record":{"harness":"codex","path":"/home/ada/.codex/sessions/bad.jsonl","environment":"linux","status":"parse_error","state":"active"}}
```

The four record kinds and all fields other than environment follow the
[version 1 record reference](contract-v1.md#record-reference). Unknown optional
object fields are accepted and ignored. An unsupported contract name, version,
kind, environment, state, or status is refused before writing. No path spelling
or receiving machine determines the source environment.

`session_snapshot.source.environment` is required and is one of `windows`,
`wsl`, `macos`, or `linux`. `source_status.environment` is also required in v2
with the same values, including for errors that produced no snapshot. Native
macOS and Linux paths remain native paths; WSL denotes sessions collected
through the Windows WSL bridge. The schema stores these values as distinct
`sessions.source_type` values.

Version 1 input remains accepted for snapshots whose environment is `windows`
or `wsl`, and for source statuses without environment. A native macOS/Linux
snapshot cannot be sent as v1. A field named `environment` on a v1 status was
previously an unknown optional field: it is ignored, not promoted to trusted
provenance. Existing session rows keep their stored source type when such a
legacy status updates them. A new legacy error placeholder alone uses the
version 1 Windows/WSL path fallback. Queued and in-flight v1 upload JSON is
never rewritten during upgrade or retry; newly queued legacy statuses also
remain v1 rather than acquiring guessed provenance. Newly queued external v1
snapshots and other record kinds also retain their accepted envelope version;
typed parsing continues to ignore unknown optional fields.

For the same harness, physical source, size and modification time, a shorter
message array normally leaves the stored snapshot intact. A missing native
session ID cannot create a second copy of that revision. Direct scans can
replace a projection, including with zero messages. When sending a scanned
session to the hub, the collector includes `session.parsed_message_count`
from the stored scan. A shorter projection must match this count and use
the same or a newer parser. For older senders without a count, only a
strictly newer parser version can shorten the projection. A changed source
revision continues to replace the previous one.

The ingestion version is separate from schema version 29, read-only query
contract version 2, and hub HTTP `/v1` protocol. Collector and hub peers still
require exact schema and ingestion-version agreement at verification. A hub
upgraded to this contract can receive existing v1 outbox records.

### Transcript launch metadata (schema 35)

The optional snapshot fields also map directly to nullable SQLite columns.

| Snapshot field | SQLite column | Transcript evidence |
| --- | --- | --- |
| `session.launch_marker` | `sessions.launch_marker` | Claude Code's first qualifying user prompt's `entrypoint`. If absent, the launch stays NULL. For Codex, the first session metadata record's scalar `source` or the tag of a recognized object source (`subagent`, `internal`, or `custom`). |
| `session.launch_originator` | `sessions.launch_originator` | Codex `session_meta.payload.originator`, for example `codex-tui`, `codex_cli_rs`, `codex_exec`, or `T3 Code`. |
| `messages[].turn_trigger` | `messages.turn_trigger` | Codex `task_started` or `turn_started` event's `turn_attribution.turn_trigger` for a user message within that local turn. |
| `messages[].submission_evidence` | `messages.submission_evidence` | The Claude user's own `entrypoint` or the Codex user's own content kind. Multiple Codex kinds use a JSON string array. |
| `messages[].claude_prompt_shape` | `messages.claude_prompt_shape` | Whether the Claude record has a user-prompt shape after checking its role, content blocks, and transcript flags. |
| `messages[].claude_native_metadata` | `messages.claude_native_metadata` | JSON with the native transcript flags and producer metadata used by the view. It also holds parser-observed indicators for tool results, generated command or hook text, and physical subagent transcripts. |
| | `messages.provenance_producer` | The local writer stamps `local_parser` when storing a local parse. Wire apply and hub receive leave the column NULL. |

**For terminal attribution, select `submission_origin = 'typed'` from the
`message_submission_origins` SQL view.** Join to `messages` on
`message_submission_origins.message_id = messages.id`, or use the view's
`session_id` to join to `sessions.id`. The view derives `typed`, `automated`,
or `unknown` from persisted evidence. Wire v2 transports evidence fields.
Readers ignore `submission_origin` and `provenance_producer` on the wire.
Only rows written by this machine's local parser can derive `typed`.
Applying a parsed snapshot or receiving it at the hub leaves it ineligible,
even when its evidence comes from a genuine CLI prompt. ToDoMax tracks only
this machine and therefore excludes sessions collected by other machines.

Claude requires a CLI launch and the prompt's own CLI entrypoint. The record
must have a user-prompt shape with prompt text, optionally accompanied by
image or document blocks. Meta, compaction, transcript-only, tool-result,
command, hook, interrupt, notification, sidechain, and subagent records are
excluded. Native generated-input flags, a wake marker, or a present
`promptSource` other than `typed` also disqualify the row. The view checks
the stored metadata independently of the prompt-shape flag.
Generated records are excluded from Claude launch inference. Subagent paths
follow the store's source policy, including case-insensitive Windows paths
and case-sensitive WSL and Linux paths.

Codex rollouts lack a trusted per-submission producer marker. App-server
callers can supply the same trigger and content kind as the terminal, and a
resumed rollout keeps its original launch metadata. The view classifies
known Codex automation, including `user.heartbeat`, as `automated` and
other Codex rows as `unknown`. Codex eligibility requires a future trusted
producer marker. The raw evidence remains available for re-ingest.

Local apply and hub receive use normal snapshot replacement. Replaying an
older snapshot can replace the stored evidence with NULL, which the view
classifies as `unknown` when evidence is absent.

See [Backfill launch metadata](../collector-setup.md#backfill-launch-metadata)
for existing transcripts.

Query responses use `codex-sessions-viewer.query` version 2, including for older
supported databases. The Rust remote reader and Dart hub reader require exactly
version 2; HTTP `/v1/query` and its request `protocol: 1` stay unchanged. There
is no legacy query-output mode. Direct SQL readers must accept the four source
values themselves.

Schema 29 rebuilds `sessions` with the expanded environment constraint. The
viewer and standalone collector disable foreign keys before beginning the
replacement transaction, retain child rows and upload state, validate foreign
keys and the restored objects before commit, then restore the original foreign
key setting. Failure or cancellation rolls back the replacement. A fresh Rust
standalone bootstrap remains one atomic transaction across all migrations.

Migration receipts use SHA256 of UTF8 SQL with CRLF normalized to LF. Both
runtimes accept existing receipts matching either the current SQL's exact LF
bytes or its uniform CRLF spelling, across all migration versions. Successful
receipt rows remain unchanged; new and retried receipts use the LF digest.
Other SQL changes and unknown hashes are refused. Mixed endings, bare CR and
BOM variants are not additional accepted historical forms. Backup and session
hashes retain their existing byte policies. Upgraded releases accept either
newline receipt; older raw-hashing binaries may reject new LF receipts.

On native hosts the existing `windows_codex_path` settings key names the local
Codex folder for compatibility; WSL folders/settings/filter choices are skipped.
Copied WSL session rows remain readable. Native paths receive no WSL aliases.
Search and session identity stay case-insensitive on every host; source-status
IDs follow the centralized host policy (Linux sensitive, Windows/macOS
insensitive). This does not make case-distinct physical WSL/Linux files aliases:
copy ranking and NULL-ID fallback association distinguish those paths. A pin
stays with its physical fallback until a stable ID is established for that source.
Windows/macOS physical path comparison retains its insensitive policy.
Native resume actions currently report unsupported; CXV-151 owns
the native launcher work.
