//! The Codex collector: parses Codex rollouts into contract records.

pub mod parser;
pub mod scanner;
pub mod session_index;
pub mod wsl;

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::contract::{
    ProjectHint, ProjectHints, SessionRef, SessionSnapshot, SourceStatus, ThreadName,
};
use crate::store::projects::resolve_windows_project;
use crate::store::{ApplySummary, Store, StoreResult, writer};

use crate::resume::{Resume, SessionDelta};
use crate::store::checkpoints;
use parser::SourceType;
use parser::{ParseError, ParseSuccess, parse_file_with};
use scanner::{ParsedRef, ScanCounts, ScanOptions, ScanRoot};

/// Snapshots per write transaction. Small batches keep the viewer's writes
/// from waiting long behind a collector.
pub const FLUSH_SESSIONS: usize = 64;
pub const FLUSH_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct CollectionBatching {
    pub sessions: usize,
    pub source_bytes: u64,
}
impl Default for CollectionBatching {
    fn default() -> Self {
        Self {
            sessions: FLUSH_SESSIONS,
            source_bytes: FLUSH_SOURCE_BYTES,
        }
    }
}

#[derive(Debug, Default)]
pub struct CollectReport {
    pub write_hold: crate::store::write_budget::WriteHoldReport,
    pub counts: ScanCounts,
    pub applied: ApplySummary,
    pub errors: Vec<SourceStatus>,
    /// The legacy cache repair's outcome, when a scan ran it.
    pub cache_repair: Option<crate::store::cache_repair::RepairReport>,
}

/// Scan Codex roots into `store` in the viewer's order: parsed sessions in
/// batches, then refined project names, then file statuses, then
/// `session_index.jsonl` thread names.
pub fn collect(
    store: &Store,
    options: &ScanOptions,
    resolve_wsl_projects: bool,
) -> StoreResult<CollectReport> {
    collect_controlled(
        store,
        options,
        resolve_wsl_projects,
        &Arc::new(AtomicBool::new(false)),
        |_, _| {},
    )
}

pub fn collect_controlled(
    store: &Store,
    options: &ScanOptions,
    resolve_wsl_projects: bool,
    cancel: &Arc<AtomicBool>,
    progress: impl FnMut(&ScanCounts, usize),
) -> StoreResult<CollectReport> {
    collect_coordinated(
        store,
        options,
        resolve_wsl_projects,
        cancel,
        progress,
        |_| Ok(true),
        CollectionBatching::default(),
    )
}

/// A GUI may grant each write batch through its own maintenance scheduler.
/// `gate(true)` acquires a lease and returns `false` when the scan was
/// cancelled instead, so the write is skipped; `gate(false)` releases a
/// granted lease even on failure.
///
/// After cancellation the scan writes nothing that a coordinating GUI would
/// have to grant: pending batches, statuses and refinements are left to the
/// next scan, which reparses the files.
pub fn collect_coordinated(
    store: &Store,
    options: &ScanOptions,
    resolve_wsl_projects: bool,
    cancel: &Arc<AtomicBool>,
    mut progress: impl FnMut(&ScanCounts, usize),
    mut gate: impl FnMut(bool) -> StoreResult<bool>,
    batching: CollectionBatching,
) -> StoreResult<CollectReport> {
    let _wait = crate::store::write_lease::LeaseWait::enter(std::time::Duration::from_secs(600));
    let holds = crate::store::write_budget::WriteHoldScope::start();
    let is_cancelled = || cancel.load(Ordering::Relaxed);
    let mut phases = crate::timing::Phases::start();
    // Count first: a lease that would find nothing to clean only makes the
    // GUI's writers wait. After a count that found nothing, only rows changed
    // since are counted (see `writer::checked_revision`).
    let revision = writer::session_revision(&store.conn)?;
    let since = writer::checked_revision(&store.conn, writer::PLACEHOLDERS_CHECKED_KEY, revision)?;
    let mut placeholders_clear = None;
    if since.is_none() || since != revision {
        if writer::session_metadata_placeholder_count_since(&store.conn, since)? > 0 {
            if gated(&mut gate, || {
                writer::clean_session_metadata_placeholders(&store.conn)
            })?
            .is_none()
            {
                cancel.store(true, Ordering::Relaxed);
            }
        } else {
            placeholders_clear = revision;
        }
    }
    phases.mark("metadata placeholders");
    let cached = writer::cached_sources(&store.conn, "codex")?;
    let known_failures = load_known_failures(&store.conn)?;
    phases.mark("load cached sources");
    let mut pending: Vec<scanner::ScanItem> = Vec::new();
    let mut pending_bytes = 0u64;
    let mut applied = ApplySummary::default();
    let committed = Cell::new(0);
    let flushes = Cell::new(0u64);
    // Started at the first WSL session and fed each parsed WSL working
    // directory, so WSL start-up and the git lookups overlap parsing.
    let mut wsl_resolver: Option<wsl::ProjectResolver> = None;
    let checkpoint_index = checkpoints::index(&store.conn, "codex")?;
    let policy = crate::resume::ResumePolicy::current();
    let mut remaining = crate::resume::MAX_DECODED_BYTES;
    let mut outcome = scanner::scan_incremental(
        options,
        &cached,
        &known_failures,
        &checkpoint_index,
        |path, fresh| {
            Ok(if fresh {
                Resume::Fresh(policy)
            } else {
                checkpoints::load_bounded(&store.conn, "codex", path, policy, &mut remaining)?
                    .map_or(Resume::Fresh(policy), Resume::From)
            })
        },
        |item| {
            let snapshot = item.snapshot();
            if resolve_wsl_projects
                && snapshot.source.environment == SourceType::Wsl.wire_name()
                && let Some(directory) = snapshot.session.working_directory_display.as_deref()
                && !crate::dart::trim(directory).is_empty()
            {
                wsl_resolver
                    .get_or_insert_with(wsl::ProjectResolver::for_current_platform)
                    .push(directory);
            }
            pending_bytes += snapshot.source.size;
            pending.push(item);
            if pending.len() >= batching.sessions.max(1)
                || pending_bytes >= batching.source_bytes.max(1)
            {
                let batch = std::mem::take(&mut pending);
                pending_bytes = 0;
                match gated(&mut gate, || apply_scan_items(store, options, batch))? {
                    Some(written) => {
                        applied.sessions += written;
                        committed.set(applied.sessions);
                        flushes.set(flushes.get() + 1);
                    }
                    None => cancel.store(true, Ordering::Relaxed),
                }
            }
            Ok::<(), crate::store::StoreError>(())
        },
        cancel,
        |counts| {
            let mut counts = counts.clone();
            counts.persistence_flushes = flushes.get();
            progress(&counts, committed.get());
        },
    )?;
    if !pending.is_empty()
        && let Some(written) = gated(&mut gate, || apply_scan_items(store, options, pending))?
    {
        applied.sessions += written;
        flushes.set(flushes.get() + 1);
    }
    outcome.counts.persistence_flushes = flushes.get();
    phases.mark("scan and write sessions");
    if !is_cancelled() {
        let hints = refined_project_hints_with(
            &outcome.parsed,
            resolve_wsl_projects,
            wsl_resolver.take(),
            cancel,
        );
        applied.project_updates += gated(&mut gate, || {
            writer::apply_project_hints(&store.conn, &hints.harness, &hints.sessions, &hints.hints)
        })?
        .unwrap_or(0);
    }
    phases.mark("project hints");
    // Every parsed batch is already written, so a complete, uncancelled
    // discovery means every reachable file now carries this parser version.
    let complete = outcome.discovery_complete && !is_cancelled();
    // Statuses are judged against the rows loaded before the scan only when
    // the scan wrote no session; otherwise every status is matched again.
    let unchanged: Vec<bool> = if applied.sessions == 0 && flushes.get() == 0 {
        let index = writer::StatusIndex::new(&cached);
        outcome
            .statuses
            .iter()
            .map(|status| index.is_unchanged(status))
            .collect()
    } else {
        vec![false; outcome.statuses.len()]
    };
    let backfill_clear = backfill_clear_revision(store)?;
    if gated(&mut gate, || {
        writer::apply_scanned_source_statuses(&store.conn, &outcome.statuses, &unchanged)?;
        if complete {
            writer::record_complete_codex_scan(&store.conn)?;
        }
        if !is_cancelled() && outcome.failures != known_failures {
            store_known_failures(&store.conn, &outcome.failures)?;
        }
        // Only a scan that wrote anyway records the cleared revisions: an
        // unchanged scan keeps zero write transactions, and the next check
        // reads only the rows changed since the recorded revision.
        if holds.report().transactions > 0 {
            writer::record_checked_revision(
                &store.conn,
                writer::PROJECT_BACKFILL_CHECKED_KEY,
                backfill_clear,
            )?;
            writer::record_checked_revision(
                &store.conn,
                writer::PLACEHOLDERS_CHECKED_KEY,
                placeholders_clear,
            )?;
        }
        Ok(())
    })?
    .is_some()
    {
        applied.statuses = outcome.statuses.len();
    }
    phases.mark("source statuses");
    let mut cache_repair = None;
    if !is_cancelled() {
        let names: Vec<ThreadName> = thread_name_records(&options.thread_names);
        applied.thread_names_changed = gated(&mut gate, || {
            writer::apply_thread_names(&store.conn, &names)
        })?
        .unwrap_or(0);
        phases.mark("thread names");
        applied.project_updates += backfill_projects(store, &mut gate, resolve_wsl_projects)?;
        phases.mark("project backfill");
        // Only unreachable or unlisted roots make discovery incomplete; a
        // file that fails to parse under a reachable root does not.
        let discovery_complete = outcome.discovery_complete;
        if !is_cancelled() {
            cache_repair = Some(crate::store::cache_repair::run(
                store,
                &options.roots,
                discovery_complete,
                cancel,
                &mut gate,
            )?);
        }
        phases.mark("cache repair check");
    }
    outcome.counts.cancelled |= is_cancelled();
    Ok(CollectReport {
        write_hold: holds.report(),
        counts: outcome.counts,
        applied,
        errors: outcome.errors,
        cache_repair,
    })
}

/// `app_metadata` key of the malformed Codex files known to the last scan.
pub const KNOWN_FAILURES_KEY: &str = "codex_scan.unchanged_parse_failures";

fn load_known_failures(conn: &rusqlite::Connection) -> StoreResult<Vec<scanner::KnownFailure>> {
    // An unreadable entry only means the files are parsed again.
    Ok(crate::store::schema::metadata(conn, KNOWN_FAILURES_KEY)?
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}

fn store_known_failures(
    conn: &rusqlite::Connection,
    failures: &[scanner::KnownFailure],
) -> StoreResult<()> {
    let value = serde_json::to_string(failures)
        .map_err(|error| crate::store::StoreError::Io(std::io::Error::other(error)))?;
    let _phase = crate::store::write_budget::write_phase("known_failures");
    let _lease = crate::store::write_lease::WriteLease::acquire(conn)?;
    crate::store::schema::begin_write(conn)?;
    let result = (|| {
        conn.execute(
            "insert into app_metadata (key, value, updated_at_utc) values (?, ?, ?)
             on conflict(key) do update set value = excluded.value, updated_at_utc = excluded.updated_at_utc",
            rusqlite::params![
                KNOWN_FAILURES_KEY,
                value,
                crate::dart::DartDateTime::now().to_iso8601()
            ],
        )?;
        Ok(())
    })();
    crate::store::schema::finish(conn, result)
}

/// The revision to record as having no project backfill candidate, checked
/// before a scan's status write so the record shares that write's lease.
/// `None` when there are candidates or the current revision is recorded.
pub fn backfill_clear_revision(store: &Store) -> StoreResult<Option<i64>> {
    let revision = writer::session_revision(&store.conn)?;
    let since =
        writer::checked_revision(&store.conn, writer::PROJECT_BACKFILL_CHECKED_KEY, revision)?;
    if since.is_some() && since == revision {
        return Ok(None);
    }
    Ok(
        writer::project_backfill_candidates_since(&store.conn, since)?
            .is_empty()
            .then_some(revision)
            .flatten(),
    )
}

/// Assign automatic projects to stored sessions of any harness that still
/// have none. The viewer used to do this while loading its list; the
/// collector owns it so the viewer never writes parsed session state.
pub fn backfill_projects(
    store: &Store,
    gate: &mut impl FnMut(bool) -> StoreResult<bool>,
    resolve_wsl_projects: bool,
) -> StoreResult<usize> {
    // Candidates depend only on session rows: after a check that found none,
    // only rows changed since can be candidates (see `writer::checked_revision`).
    let revision = writer::session_revision(&store.conn)?;
    let since =
        writer::checked_revision(&store.conn, writer::PROJECT_BACKFILL_CHECKED_KEY, revision)?;
    if since.is_some() && since == revision {
        return Ok(0);
    }
    let candidates = writer::project_backfill_candidates_since(&store.conn, since)?;
    if candidates.is_empty() {
        return Ok(0);
    }
    let mut hints: Vec<ProjectHint> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut wsl_paths: Vec<String> = Vec::new();
    for candidate in &candidates {
        let path = crate::dart::trim(&candidate.working_directory).to_owned();
        match candidate.source_type {
            SourceType::Windows => {
                if seen.insert(format!("windows|{path}"), ()).is_none()
                    && let Some(name) = resolve_windows_project(&path)
                {
                    hints.push(ProjectHint {
                        working_directory: path,
                        project_name: name,
                    });
                }
            }
            SourceType::Wsl => {
                if seen.insert(format!("wsl|{path}"), ()).is_none() {
                    wsl_paths.push(path);
                }
            }
            SourceType::Macos | SourceType::Linux => {
                if seen.insert(format!("native|{path}"), ()).is_none()
                    && let Some(name) = resolve_windows_project(&path)
                {
                    hints.push(ProjectHint {
                        working_directory: path,
                        project_name: name,
                    });
                }
            }
        }
    }
    if resolve_wsl_projects {
        for (path, name) in wsl::resolve_project_names(&wsl_paths) {
            hints.push(ProjectHint {
                working_directory: path,
                project_name: name,
            });
        }
    }
    Ok(gated(gate, || writer::apply_project_backfill(&store.conn, &hints))?.unwrap_or(0))
}

/// Run `write` under a lease. `None` means the lease was refused because the
/// scan was cancelled, so the write did not run.
pub fn gated<T>(
    gate: &mut impl FnMut(bool) -> StoreResult<bool>,
    write: impl FnOnce() -> StoreResult<T>,
) -> StoreResult<Option<T>> {
    crate::store::write_lease::before_viewer_grant()?;
    if !gate(true)? {
        return Ok(None);
    }
    let result = write();
    let released = gate(false);
    match result {
        Ok(value) => {
            released?;
            Ok(Some(value))
        }
        Err(error) => Err(error),
    }
}

pub fn thread_name_records(
    names: &HashMap<String, session_index::ThreadNameEntry>,
) -> Vec<ThreadName> {
    let mut records: Vec<ThreadName> = names
        .values()
        .map(|entry| ThreadName {
            harness: "codex".to_owned(),
            session_id: entry.id.clone(),
            thread_name: entry.thread_name.clone(),
        })
        .collect();
    records.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    records
}

/// `_applyResolvedProjectsForParsedCandidates`: names for every parsed
/// session's working directory, with WSL names from `git` inside WSL.
pub fn refined_project_hints(parsed: &[ParsedRef], resolve_wsl_projects: bool) -> ProjectHints {
    refined_project_hints_with(parsed, resolve_wsl_projects, None, &AtomicBool::new(false))
}

/// [`refined_project_hints`] with an already started WSL resolver, if any.
fn refined_project_hints_with(
    parsed: &[ParsedRef],
    resolve_wsl_projects: bool,
    wsl_resolver: Option<wsl::ProjectResolver>,
    cancel: &AtomicBool,
) -> ProjectHints {
    let mut hints: Vec<ProjectHint> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut wsl_paths: Vec<String> = Vec::new();
    for session in parsed {
        let Some(directory) = session.working_directory.as_deref() else {
            continue;
        };
        let path = crate::dart::trim(directory).to_owned();
        if path.is_empty() {
            continue;
        }
        match session.source_type {
            SourceType::Windows => {
                if seen.insert(format!("windows|{path}"), ()).is_none()
                    && let Some(name) = resolve_windows_project(&path)
                {
                    hints.push(ProjectHint {
                        working_directory: path,
                        project_name: name,
                    });
                }
            }
            SourceType::Wsl => {
                if seen.insert(format!("wsl|{path}"), ()).is_none() {
                    wsl_paths.push(path);
                }
            }
            SourceType::Macos | SourceType::Linux => {
                if seen.insert(format!("native|{path}"), ()).is_none()
                    && let Some(name) = resolve_windows_project(&path)
                {
                    hints.push(ProjectHint {
                        working_directory: path,
                        project_name: name,
                    });
                }
            }
        }
    }
    if resolve_wsl_projects {
        let resolver = wsl_resolver
            .or_else(|| (!wsl_paths.is_empty()).then(wsl::ProjectResolver::for_current_platform));
        let names = crate::timing::timed("project hints: wsl resolve", || match resolver {
            Some(resolver) => resolver.resolve(&wsl_paths, cancel, wsl::RESOLVE_TIMEOUT),
            None => HashMap::new(),
        });
        for (path, name) in names {
            hints.push(ProjectHint {
                working_directory: path,
                project_name: name,
            });
        }
    }
    ProjectHints {
        harness: "codex".to_owned(),
        sessions: parsed
            .iter()
            .map(|session| SessionRef {
                session_id: session.session_id.clone(),
                source_path: session.source_path.clone(),
            })
            .collect(),
        hints,
    }
}

pub fn scanner_status_for(error: &ParseError) -> &'static str {
    scanner::parse_error_status(error)
}

/// The snapshot for one parsed file under `root`.
pub fn snapshot_for(
    options: &ScanOptions,
    root: &ScanRoot,
    success: &ParseSuccess,
) -> SessionSnapshot {
    scanner::build_snapshot(
        options,
        &root.path,
        root.source_type,
        root.source_state,
        success,
        &mut HashMap::new(),
    )
}

/// The project a resolver already found for a WSL session, as a hint, while
/// its working directory is unchanged. A folder-name fallback is not kept.
fn stored_wsl_project(store: &Store, parsed: &ParsedRef) -> StoreResult<Option<ProjectHint>> {
    let Some(directory) = parsed.working_directory.as_deref() else {
        return Ok(None);
    };
    if parsed.source_type != SourceType::Wsl || crate::dart::trim(directory).is_empty() {
        return Ok(None);
    }
    let session = SessionRef {
        session_id: parsed.session_id.clone(),
        source_path: parsed.source_path.clone(),
    };
    Ok(
        writer::stored_refined_project(&store.conn, &session, "codex", directory)?.map(|name| {
            ProjectHint {
                working_directory: crate::dart::trim(directory).to_owned(),
                project_name: name,
            }
        }),
    )
}

/// Ingest one Codex file, as if a scan had found only that file changed.
pub fn collect_file(
    store: &Store,
    options: &ScanOptions,
    root: &ScanRoot,
    resolve_wsl_projects: bool,
) -> StoreResult<CollectReport> {
    collect_file_with(store, options, root, |paths| {
        if resolve_wsl_projects {
            wsl::resolve_project_names(paths)
        } else {
            HashMap::new()
        }
    })
}

/// [`collect_file`] with the WSL git-root lookup supplied by the caller. It
/// runs only for a WSL session whose stored project cannot be reused, so a
/// reload does not wait for a cold WSL start (T-172).
pub fn collect_file_with(
    store: &Store,
    options: &ScanOptions,
    root: &ScanRoot,
    resolve_wsl: impl FnOnce(&[String]) -> HashMap<String, String>,
) -> StoreResult<CollectReport> {
    let _lease = crate::store::write_lease::WriteLease::acquire(&store.conn)?;
    let holds = crate::store::write_budget::WriteHoldScope::start();
    let mut counts = ScanCounts {
        files_found: 1,
        ..ScanCounts::default()
    };
    let mut applied = ApplySummary::default();
    let mut errors = Vec::new();
    let mut phases = crate::timing::Phases::start();
    if !options.force
        && let Some(cached) = writer::cached_source_by_path(&store.conn, "codex", &root.path)?
        && cached.parse_options_hash.as_deref()
            == Some(
                crate::resume::CheckpointOptions::from(options.parser)
                    .digest()
                    .as_str(),
            )
        && scanner::source_unchanged(std::fs::metadata(&root.path).ok().as_ref(), &cached, true)
    {
        counts.files_skipped = 1;
        return Ok(CollectReport {
            write_hold: holds.report(),
            counts,
            applied,
            errors,
            cache_repair: None,
        });
    }
    let resume = checkpoints::resume(&store.conn, "codex", &root.path, options.force)?;
    phases.mark("load checkpoint");
    let loaded = match &resume {
        Resume::From(cp) => Some(crate::resume::ResumeReceipt::from(cp)),
        _ => None,
    };
    let status = match parse_file_with(&root.path, options.parser, resume) {
        Ok(mut parsed_result) => {
            phases.mark(&format!("parse {:?}", parsed_result.outcome));
            let success = &parsed_result.success;
            counts.files_parsed = 1;
            let snapshot = snapshot_for(options, root, success);
            let status = SourceStatus {
                harness: "codex".to_owned(),
                path: root.path.clone(),
                environment: Some(root.source_type.wire_name().to_owned()),
                status: snapshot.source.status.clone(),
                state: root.source_state.to_owned(),
                message: None,
            };
            let parsed = ParsedRef {
                session_id: success.session.session_id.clone(),
                source_path: root.path.clone(),
                working_directory: success.session.working_directory_display.clone(),
                source_type: root.source_type,
            };
            let session_id = success.session.session_id.clone();
            // A WSL session whose working directory did not change keeps the
            // git-root project a resolver found: asking `wsl.exe` again can
            // wait ~12 s for a stopped distro to start (T-172). A changed
            // directory or a folder-name fallback is resolved again.
            let kept = stored_wsl_project(store, &parsed)?;
            let mut hints = refined_project_hints(std::slice::from_ref(&parsed), false);
            let unresolved = parsed
                .working_directory
                .as_deref()
                .map(crate::dart::trim)
                .filter(|dir| {
                    parsed.source_type == SourceType::Wsl && kept.is_none() && !dir.is_empty()
                });
            hints.hints.extend(kept);
            let name = session_id
                .as_deref()
                .and_then(|id| options.thread_names.get(crate::dart::trim(id)))
                .map(|entry| ThreadName {
                    harness: "codex".to_owned(),
                    session_id: entry.id.clone(),
                    thread_name: entry.thread_name.clone(),
                });
            // Commit first if a cold WSL start could delay visibility.
            let (mut metadata, deferred) = match unresolved {
                Some(dir) => (None, Some((dir, hints, name, status))),
                None => (
                    Some(writer::FileMetadata::new(status, Some(hints), name)?),
                    None,
                ),
            };
            let is_delta = parsed_result.scope.is_some();
            let delta = parsed_result
                .scope
                .take()
                .zip(loaded.as_ref())
                .map(|(scope, loaded)| {
                    SessionDelta::new(
                        snapshot.clone(),
                        scope,
                        parsed_result.checkpoint.clone(),
                        loaded,
                    )
                });
            let stale = if let Some(delta) = delta {
                writer::apply_deltas_with_metadata(&store.conn, vec![delta], metadata.as_mut())?
                    == [writer::DeltaOutcome::Stale]
            } else {
                false
            };
            if !is_delta || stale {
                if stale {
                    parsed_result = parse_file_with(
                        &root.path,
                        options.parser,
                        Resume::Fresh(crate::resume::ResumePolicy::current()),
                    )
                    .map_err(|e| crate::store::StoreError::Refused(e.display_message()))?;
                }
                let full = if stale {
                    snapshot_for(options, root, &parsed_result.success)
                } else {
                    snapshot
                };
                let records = parsed_result
                    .checkpoint
                    .map(|cp| (root.path.clone(), cp))
                    .into_iter()
                    .collect();
                applied.sessions = writer::apply_local_snapshots(
                    &store.conn,
                    vec![full],
                    records,
                    Some(options.parser.into()),
                    metadata.as_mut(),
                )?;
            } else {
                applied.sessions = 1;
            }
            phases.mark("write session");
            if let Some((directory, mut hints, name, status)) = deferred {
                let names = crate::timing::timed("project hints: wsl resolve", || {
                    resolve_wsl(&[directory.to_owned()])
                });
                hints
                    .hints
                    .extend(names.into_iter().map(|(path, name)| ProjectHint {
                        working_directory: path,
                        project_name: name,
                    }));
                metadata = Some(writer::FileMetadata::new(status, Some(hints), name)?);
            }
            if let Some(extra) = metadata {
                applied.add(&extra.finish(&store.conn)?);
            }
            None
        }
        Err(error) => {
            counts.files_failed = 1;
            let status = SourceStatus {
                harness: "codex".to_owned(),
                path: root.path.clone(),
                environment: Some(root.source_type.wire_name().to_owned()),
                status: scanner::parse_error_status(&error).to_owned(),
                state: root.source_state.to_owned(),
                message: Some(error.display_message()),
            };
            errors.push(status.clone());
            Some(status)
        }
    };
    if let Some(status) = status {
        writer::apply_source_statuses(&store.conn, &[status])?;
        applied.statuses = 1;
    }
    phases.mark("statuses");
    Ok(CollectReport {
        write_hold: holds.report(),
        counts,
        applied,
        errors,
        cache_repair: None,
    })
}

fn apply_scan_items(
    store: &Store,
    options: &ScanOptions,
    items: Vec<scanner::ScanItem>,
) -> StoreResult<usize> {
    let mut snapshots = Vec::new();
    let mut records = HashMap::new();
    let mut deltas = Vec::new();
    for item in items {
        match item {
            scanner::ScanItem::Full(snapshot, record) => {
                if let Some(record) = record {
                    records.insert(snapshot.source.path.clone(), record);
                }
                snapshots.push(*snapshot);
            }
            scanner::ScanItem::Delta(delta) => deltas.push(*delta),
        }
    }
    let sources: Vec<_> = deltas
        .iter()
        .map(|delta| delta.snapshot.source.clone())
        .collect();
    let outcomes = writer::apply_session_deltas(&store.conn, deltas)?;
    let mut count = 0;
    for (source, outcome) in sources.into_iter().zip(outcomes) {
        if outcome == writer::DeltaOutcome::Applied {
            count += 1;
            continue;
        }
        let path = source.path;
        let root = ScanRoot {
            path: path.clone(),
            availability_root_path: None,
            source_type: SourceType::from_wire(&source.environment).unwrap_or(SourceType::Windows),
            source_state: if source.state == "codex_archived" {
                "codex_archived"
            } else {
                "active"
            },
        };
        let parsed = parse_file_with(
            &path,
            options.parser,
            Resume::Fresh(crate::resume::ResumePolicy::current()),
        )
        .map_err(|e| crate::store::StoreError::Refused(e.display_message()))?;
        if let Some(record) = parsed.checkpoint {
            records.insert(path, record);
        }
        snapshots.push(snapshot_for(options, &root, &parsed.success));
    }
    if !snapshots.is_empty() {
        count += writer::apply_session_batch_with_checkpoints(
            &store.conn,
            snapshots,
            records,
            Some(options.parser.into()),
        )?;
    }
    Ok(count)
}
