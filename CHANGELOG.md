# Changelog

## [Unreleased]

- Schema 35 stores Claude Code and Codex launch metadata. The
  `message_submission_origins` view identifies eligible locally parsed Claude
  CLI prompts. Imported records and Codex turns never count as typed prompts.
  Upgrade the viewer, collector and hub together. A forced scan fills the new
  fields wherever the original transcripts remain available.

- Upgraded to Flutter 3.50.4 and the native window and display APIs. Window
  placement now ignores minimized coordinates and saves the latest bounds
  during rapid resizes.

- `query search` chooses its page on narrow columns and reads message text and
  snippets only for the returned rows. With project, path, harness or machine
  filters it can start from the matching sessions instead of every full-text
  hit. Common terms ran 0.1-0.5 s instead of up to 5.7 s on a 2.28 M-message
  copy; pages and cursors are unchanged.

- Query errors now carry a `code` (`usage`, `refused`, `not_found`, `timeout`,
  `failed`). The hub's `/v1/query` answers 400, 403, 404, 504 or 500 with the
  original message instead of 404 "query failed", and the CLI waits 30 s for
  the hub, beyond the 10 s query limit.

- `query status` adds `message_search_index` (`ready`, `legacy_backfill`), so a
  database created empty no longer looks like an unfinished search backfill.

- Removed `sqlite3_flutter_libs`. The Dart `sqlite3` package bundles SQLite through its native-asset hook (CXV-226).

- Updated the Dart SQLite package to 3.9.2, which fixes duplicate native
  finalization when a worker isolate is killed during SQLite cleanup.
  Maintenance cancellation now uses the package's interrupt API (CXV-209).

- Restored legacy packed hub queue rows now resend the current stored session.
  Rows without a stored session are dropped and counted in hub sync's
  `pruned_dead_letters` count, without decoding old payloads. In-flight batches
  retain their identity even when pruning leaves no records (CXV-221).

- Settings now offers an explicit full reparse when history parsing settings
  change. The reparse continues when you navigate away, with progress and
  cancellation available in Settings (CXV-220).

- Collector WAL checkpoints run between write transactions. The resident also
  checkpoints after 30 seconds idle. One-shot commands and the hub server
  checkpoint when the store closes if the WAL has reached 1,000 frames.
  Write-hold timings exclude checkpoints, which are reported separately when
  collector timing logging is enabled. Hard-budget warnings for owned write
  transactions now require timing logging too (CXV-187).

- Hub sync now builds each session snapshot from its latest stored rows at send
  time. Repeated turns queue one small reference; reasoning/cache-write tokens
  and project hints survive rebuilding. Existing queued plain payloads still
  deliver once. Packed rows, never written by a tagged release, are resent
  from stored rows by `record_key`. Unsent changes of a locally deleted session
  are dropped; the hub keeps its last received copy. Update the viewer,
  collector and hub together.

- Source availability checks use indexed session paths instead of loading the
  whole session table, keeping scans responsive as history grows (CXV-216).
- Quiet scans reuse hub status plans without probing or rewriting unchanged
  queue state. Interrupted hub disable/resync operations recover before the
  next session write (CXV-218).
- Growing Codex and Claude files parse only appended complete lines and update
  the affected rows. Once a file settles, one full parse verifies the result.
  On the 79 MB Codex rollout, reads per turn fell from 201 to 10.9 MiB and
  writes from 3.41 to 0.72 MiB with the combined collector improvements (CXV-215).
- Deploy all binaries and the hub server together: schema 34.

### Changed
- Built with Flutter 3.47.9 and Rust 1.99.1. Dart packages are updated, including sqlite3 3.8.0, and so are the collector crates, including zstd 0.14 and rusqlite 0.41.1 (bundled SQLite 3.54.1). Collector hooks now use exclusive connection access. screen_retriever stays at 0.2 because window_manager requires it.

### Fixed
- The background collector wrote far more to disk than its work needed. With a hub paired, every ingest of a changed session stored the whole session snapshot in the upload outbox again, and a Claude Stop hook re-read and re-queued every unchanged subagent transcript. Snapshots now queue small stored-row references, an unchanged snapshot is not queued again, and unchanged subagent transcripts are skipped: the preceding compression-only release reduced one turn of a 79 MB Codex rollout from 17.4 MB to 3.4 MB; the combined stored-row and incremental parsing improvements reduce this to 0.72 MiB per turn. Idle scans no longer re-read malformed rollouts or read the whole sessions table several times, cutting the bytes read per idle cycle by about 73% on a 78,000-session database. Every collector that writes or syncs a database must be updated together, because the stored-row token fields require the matching schema.
- Stopping database maintenance on Linux now interrupts the running SQLite statement, using sqlite3 3.9.0, so cancelled index builds roll back without advancing their checkpoints.
- Collector connections disable unused SQLite heap accounting before initialization, avoiding a global allocation mutex that stalled parallel database setup.
- The resident preserves clients that connect while a Windows pipe accept poll is being cancelled, instead of disconnecting them before reading their request.
- The viewer bridge now retries a disconnected hello during reconnection within its existing startup deadline, so a dying collector does not end recovery early.
- `resident stop` no longer fails after 10 seconds when the collector is at its connection limit; it repeats the shutdown request until the collector stops.
- A hook entry whose retry timer fired slightly before its retry time could wait for the 30-second queue sweep. It now stays scheduled.

## [1.0.0] - 2026-10-29

First public release, with Windows and Linux x64 builds, under the MIT license. The collector now reports version 1.0.0, like the app; a resident started by an older collector is replaced when a 1.0.0 viewer connects. On Linux, stopping a database maintenance job waits for its current step, because the bundled SQLite does not export `sqlite3_interrupt`.

- Full rescans prepare session rows, content hashes and hub envelopes before taking the database write lock, and group unchanged sessions by predicted write cost, including large sessions. Transactions retain the 150 ms viewer-write gap; changed large sessions and identity merges remain isolated.
- Hub sync reconstructs size-refused dead letters under the collector lease before taking SQLite's write lock, then commits each current snapshot/status pair and deletes its old letter in separate chunks with the existing 150 ms viewer-write gap. Historical payloads are never replayed.

### Added
- Hub uploads negotiate zstd compression to deliver larger session snapshots; sync requeues local size refusals that now fit and clears superseded, orphaned and delivered dead letters.
- The collector reads Codex rollouts that Codex compressed to `.jsonl.zst`. They were reported as unsupported files, so their sessions showed as missing and never reached a hub; the next scan collects them again. A compressed copy now replaces the stored row of its deleted plain file instead of losing to it on file size, and merging the old placeholder row no longer runs a full foreign-key check of the database, which took about ten seconds per session on a large database.
- Added `hub backfill`, which queues stored sessions whose source files are gone, rebuilt from the local database, so a hub receives history collected before pairing.
- Added a Projects screen: a searchable project list sorted by name or last activity in either direction, and for the selected project its folder rules (with how many sessions each places and which more specific rules take sessions from it), the folders it was detected from, and its sessions moved by hand. Add, change, move, or remove folder rules, merge a detected folder or a whole project into another project, or reset manual moves; every change offers Undo. Open it from the rail, from a session's menus, or from Manage folder rules… in the Move to project dialog.
- Added Show sessions on a project, which opens the Sessions screen filtered to it with the other filters cleared, so older and archived sessions of that project are included.
- Folder rules now prefer the more specific folder, so a rule for a worktree wins over an older rule for its parent folder.
- Added Move to project… to the session More menu and row menu. It moves one session, or every session from a folder and its subfolders, to an existing or new project; use the folder choice to merge a worktree back into its main project. The dialog says how the session got its project and can undo a manual move or remove the folder rule.
- Added context-aware Ctrl+C: it copies the selected message in the conversation, the whole command in a command preview, or the selected session's path, and leaves text fields and selected text to the normal copy.
- Added voice-over sounds (a warm, cheerful ElevenLabs Bella voice) for scan started, scan finished, copied, export finished, parse errors, and database errors, with a screen reader announcement when a sound cannot play.
- Added a keyboard shortcuts dialog (F1 or the Shortcuts button in the navigation rail) and the documented Ctrl+L (go to filters) and Ctrl+E (export the selected session) shortcuts.
- Wired the Logs screen to the stored log entries, with copy, open log file, open logs folder, and clear entries older than 7 days.
- Added a session Stats tab: active time split into model work, tool execution, and subagent waits; token split by agent, token type, and message kind; per-tool calls, failures, and time; models with reasoning effort; and a subagent table with kind (preconfigured role or generic), model, tokens and share, tool calls, active time, and cost. Timing is read on demand from the local session files.
- Added find-in-conversation with match highlighting, a match counter, Enter/Shift+Enter and F3 navigation, per-message match counts in the message index, and full-session search for paged sessions.
- Added working Project, Model, and Tag session filters, removable chips for every active filter, and a "N of M shown" summary.
- Added Ctrl+F (session search, or find in the conversation when it has focus) and F5 (refresh) shortcuts, and a draggable split between the session list and the detail pane.
- Added a visible startup usage migration with a verified pre-upgrade backup, resumable batches, historical pricing, parity checks, and rollback before normal writes resume.
- Added configurable daily OpenRouter price refresh and weekly database optimization, with saved job status, bounded retries, manual refresh, and accessible progress in Settings. Database writers share a queue; catalog downloads do not hold it.
- Added explicit active/archived Codex source lifecycle tracking and a one-time, audited legacy-cache repair with verified SQLite backup and fail-closed recovery checks.
- Added resumable background backfill for historical message search rows plus a Settings diagnostic for indexed and remaining message-search counts.
- Added a persisted `app.start_with_windows` setting, defaulted on, exposed in Settings under Application, and wired to the current-user Windows Run key.
- Added subagent-aware session grouping, main/subagent usage rollups, and origin breakdowns in Usage statistics.
- Added a persisted `ui.motion` setting with `system`, `reduced`, and `normal` choices exposed in Settings.
- Added an ignored private-corpus benchmark mode for realistic aggregate session scan timing.
- Added persisted Sessions table column widths, multi-column sorting, right-click sort options, per-cell screen-reader semantics, and minute-by-minute relative last-message dates.
- Wired production session refresh to load settings, scan configured Codex roots, persist parsed sessions to SQLite, and show real Sessions rows.
- Added Sessions empty states for no supported files, filter-empty results, unreachable paths, and refresh failures.
- Added explicit Settings units and helper text for scanner, font, pricing, path, terminal, and voice-over fields.
- Added a local benchmark harness and baseline report for scanner, parser, cache skip, SQLite search, and release packaging timings.
- Added an explicit app composition boundary so production screen wiring lives in the app layer and the shell renders injected screens.
- Wired session row actions plus message, command, and detail copy buttons to callbacks or clipboard behavior.
- Removed remaining production no-op UI handlers and added unavailable reasons for disabled session filters.

### Changed
- Moved Codex collection to `Stop` and `Interrupt` lifecycle hooks receiving JSON through stdin, avoiding oversized Windows notification arguments while preserving durable queues and resident/fallback collection. Supported legacy computer-use chains migrate to a separate bounded metadata adapter for `Stop`, `Interrupt`, and `SubagentStop`; removing collection retains cleanup.
- Updated Codex hook setup, detection, repair, and removal together, with configuration backups, rollback, idempotent installation, and preservation of unrelated hooks, account links, permissions, and trust state. Unsafe mixed-group edits and unknown notification contracts are refused. New or changed hooks require `/hooks` review in each active Windows/WSL account context and a session restart. The Codex app can reinstall legacy notify at computer-use startup/helper refresh; restart stability and active cleanup/reacquisition remain unverified.
- Fixed Windows test-environment restoration so absent environment variables remain absent instead of becoming empty strings, preventing an unintended Pub cache in the app directory. Normalized Rust test sandbox paths to preserve Windows fixture ownership checks with mixed path separators.
- The Show icons and Show text on buttons settings now apply to the app's buttons; an icon-only button keeps its label as tooltip and accessible name.
- Add/remove tags works again; its dialog was opened from above the navigator and failed.
- Apply the theme, UI density, and font size settings; they were saved but ignored.
- Show pin and archive changes immediately, and say when an archived session is hidden by the current filter.
- Re-parse this session now re-reads only that session file and refreshes its row, instead of running an incremental scan of everything.
- Run and Edit and run in the session details now launch the (edited) command without a shell; they previously always failed.
- Export Markdown in the session details is enabled; the export callback was not passed to the Sessions screen.
- The unreachable-path recovery button is labeled Retry scan, which is what it does.
- Redesigned session detail: a compact header, one primary Resume in terminal action with the rest in More, and Conversation, Stats, Details, and Focus reader tabs that fill the pane instead of a fixed-height conversation below collapsible panels.
- The conversation shows only user prompts and assistant replies by default; tool calls and reasoning are one toggle away. Long messages expand in place instead of scrolling inside a 150-pixel box, and prompts are tinted so turns are easy to scan.
- Reorganized session filters into search, time, and refresh, then compact facet menus; viewer archive, named-only, newest-per-project, path, and thread-name filters moved under More filters, which opens automatically when one of them is active.
- Let pricing and interactive writes run between session-scan batches while preserving a single scan owner. Distinguish downloaded prices waiting for the database writer from prices being stored.
- Reduce the parsed-source batch threshold from 512 MiB to 32 MiB to yield the writer more frequently; individual large sessions remain atomic.
- Index the nullable tool-call message foreign key in schema 17 so replacing messages does not repeatedly scan every unrelated tool call. Preserve cascade behavior and optimize after the migration.
- Make keyboard-focused navigation announce destination names with tab positions and selection state in screen readers.
- Keep cached session lists on the existing activity index when status statistics are skewed, avoiding a full-list temporary sort while preserving primary-key detail reads.
- Preserve provider price precision beyond 18 decimal places in cached-history migration and exact cost arithmetic, including observed 22-place cache-write rates.
- Persist session activity ordering so metadata edits do not reorder Sessions or search results. Use the measured visible-session index, shrink the billable-day and running-job indexes, and remove unused or redundant indexes.
- Run SQLite optimization after each committed schema migration and retry failed statistics updates without undoing the migration. Repricing refreshes displayed costs from persisted projections without rescanning sessions.
- Persisted observed provider and local price history with exact per-event cost bases. Reasoning replaces completion pricing for its subset, and all matching provider rules apply in order. Price, policy, and calculation-version changes invalidate affected costs until atomic repricing completes; Usage and session rows disclose updating, unknown, and partial estimates.
- Moved post-cutover Usage reads to persisted daily projections, with atomic branch-dependent updates, dirty-cost exclusion, and bounded shadow initialization. Period filters now reload statistics and preserve their selection across navigation; custom dates use whole UTC days.
- Preserved detected project assignments beneath masks and manual overrides during rescans and migration; post-cutover mask edits remap deduplicated path contexts without rewriting usage events or daily projections.
- Added durable maintenance checkpoints, verified migration backups and disk-space checks, and a startup progress dialog with safe stop and resume. Atomic SQLite work can be interrupted without advancing its checkpoint.
- Kept newly opened normal database connections read-only while a usage migration is unfinished, including interrupted or failed attempts; only explicit maintenance connections can write until a successful retry completes.
- Supervised parser-worker failures and made cache maintenance cancellable, skipping no-op backups and removing backups from failed or cancelled repair attempts.
- Made packaged startup resolve logs, SQL, settings, and other executable-owned resources from the executable directory even when launched with another working directory.
- Streamed fixed-snapshot JSONL parsing and serialized persistence in count- and byte-bounded batches, removing redundant full-file hash reads and sharply reducing forced-scan memory use.
- Prevented duplicate viewer processes from racing database startup and migrations by holding a process-lifetime app-instance lock.
- Indexed migration 11's temporary identity tables so large existing databases avoid unindexed correlated lookups during the stable-session rewrite.
- Added bounded, cancellation-aware retries for temporarily unavailable WSL session roots while keeping Windows roots fail-fast.
- Avoided writer contention during cached pricing reads and batched changed pricing overrides into atomic transactions.
- Reworked full-text search to index canonical message and optional tool-output rows without copying conversation text into session search.
- Made conversation messages individually focusable for screen readers and labeled the virtualized message list as a conversation region.
- Exposed Open terminal and resume in each session row's More menu alongside Open terminal and fork.
- Improved window placement restore so maximized state is saved separately from restored bounds and invalid saved bounds are clamped to the current display.
- Stabilized parsed session row identity so growing JSONL files update the same row and existing duplicate snapshots collapse while retaining local metadata.
- Improved Sessions table filtering, row identity, count formatting, row actions, scan-status wording, and empty-detail guidance for clearer desktop and screen-reader use.
- Hid injected AGENTS.md instruction blocks from conversation messages, collapsed duplicated echoed user prompts, and show missing per-message token counts as unknown instead of `0 tokens`.
- Made startup cached session loading lighter and non-blocking by streaming newest-first cached rows from a background isolate, skipping list-level pricing work, batching tag reads, and keeping richer cost/token detail loading lazy per selected session.
- Moved the Sessions visible count into the header, added a cached-load progress line with a compact spinner and total count, and auto-detected project names from each session working directory while preserving manual project overrides.
- Backfilled auto-detected project names for older cached sessions, removed placeholder values from Sessions table cells, animated active load/scan status, and started a scan automatically after cached startup rows finish loading.
- Removed the Sessions title column, stopped deriving JSONL titles from first user messages, hid empty title headers in session details, and cleaned placeholder `auto` summaries plus AGENTS-instruction titles from cached metadata.
- Added a Sessions table filter that shows only the newest session per project while leaving sessions with no project ungrouped.

### Removed
- Removed the Native title bar setting; the app always uses the Windows title bar.
