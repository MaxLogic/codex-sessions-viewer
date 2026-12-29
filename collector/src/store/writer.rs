//! Applies contract records: the only writer of parsed session state. The SQL
//! began as a port of the viewer's retired Dart scan writer, and the daily
//! usage projection matches `UsageSummaryRepository`, which the viewer still
//! uses for its own repricing. Every write runs in a short `BEGIN IMMEDIATE`
//! transaction. A per-call collector lease fences other collectors across
//! chunks; SQLite locks and its busy timeout serialize individual chunks with
//! the viewer.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use sha2::{Digest, Sha256};

use super::checkpoints;
use crate::codex::parser::{SourceType, Usage, is_compressed_jsonl};
use crate::contract::{
    MessageRecord, ProjectHint, ProjectHints, Record, SessionRef, SessionSnapshot, SourceStatus,
    ThreadName, ToolCallRecord, UsageRecord, parse_time,
};
use crate::dart::{DartDateTime, compare_utf16, to_lower, trim};
use crate::hub_client;
use crate::path_mapping::{
    HOST_PATHS_ARE_CASE_SENSITIVE, canonical_scan_path, normalize_identity_path,
    normalize_windows_path, physical_paths_are_case_sensitive,
};
use crate::resume::{CheckpointRecord, DeltaScope, SessionDelta, SessionTotals};

use super::projects::{
    ProjectMask, ProjectResolver, active_masks, lookup_project_id, lookup_usage_path_context,
    refresh_session_project, refresh_session_project_with_masks, resolve_usage_path_context,
    upsert_auto_project,
};
use super::schema::{
    StoreError, StoreResult, begin_write, check_parser_version, finish, parser_version_key,
};

pub const USAGE_COST_PROJECTION_VERSION: i64 = 1;

/// The `sessions.id` for a harness session. Codex keeps the viewer's
/// historical form; other harnesses are namespaced so IDs cannot collide.
pub fn session_row_id(harness: &str, session_id: Option<&str>, source_path: &str) -> String {
    let stable = session_id.map(trim).unwrap_or("");
    let local = if stable.is_empty() {
        format!("source:{source_path}")
    } else {
        format!("session:{stable}")
    };
    if harness == "codex" {
        local
    } else {
        format!("{harness}:{local}")
    }
}

fn source_type(snapshot: &SessionSnapshot) -> SourceType {
    SourceType::from_wire(&snapshot.source.environment).unwrap_or(SourceType::Windows)
}

fn lifecycle_preference(state: &str) -> i32 {
    match state {
        "active" => 2,
        "codex_archived" => 1,
        _ => 0,
    }
}

fn normalize_state(state: Option<&str>) -> &str {
    match state {
        Some("codex_archived") => "codex_archived",
        Some("missing") => "missing",
        _ => "active",
    }
}

/// `_SessionCandidateEvidence`.
struct Evidence {
    source_path: String,
    source_type: SourceType,
    source_state: String,
    is_valid_parse: bool,
    last_evidence_utc: Option<DartDateTime>,
    modified_utc: Option<DartDateTime>,
    file_size: i64,
}

impl Evidence {
    fn from_snapshot(snapshot: &SessionSnapshot) -> Self {
        Self {
            source_path: snapshot.source.path.clone(),
            source_type: source_type(snapshot),
            source_state: snapshot.source.state.clone(),
            is_valid_parse: true,
            last_evidence_utc: parse_time(snapshot.session.last_message_at_utc.as_deref())
                .or_else(|| parse_time(snapshot.session.started_at_utc.as_deref())),
            modified_utc: DartDateTime::try_parse(&snapshot.source.modified_utc),
            file_size: snapshot.source.size as i64,
        }
    }
}

fn compare_nullable(left: Option<DartDateTime>, right: Option<DartDateTime>) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(left), Some(right)) => left.cmp(&right),
    }
}

/// `_compareSessionCandidates`.
fn compare_candidates(left: &Evidence, right: &Evidence) -> Ordering {
    left.is_valid_parse
        .cmp(&right.is_valid_parse)
        .then_with(|| compare_nullable(left.last_evidence_utc, right.last_evidence_utc))
        .then_with(|| compare_nullable(left.modified_utc, right.modified_utc))
        .then_with(|| {
            // A compressed rollout is smaller than the same content plain;
            // only sizes of the same encoding say which copy is longer.
            if is_compressed_jsonl(&left.source_path) == is_compressed_jsonl(&right.source_path) {
                left.file_size.cmp(&right.file_size)
            } else {
                Ordering::Equal
            }
        })
        .then_with(|| {
            lifecycle_preference(&left.source_state).cmp(&lifecycle_preference(&right.source_state))
        })
        .then_with(|| {
            let case_sensitive = physical_paths_are_case_sensitive(left.source_type)
                || physical_paths_are_case_sensitive(right.source_type);
            let (left_path, right_path) = if case_sensitive {
                (left.source_path.clone(), right.source_path.clone())
            } else {
                (to_lower(&left.source_path), to_lower(&right.source_path))
            };
            compare_utf16(&right_path, &left_path)
        })
}

/// `_canonicalScannedSessions`: the best snapshot per row ID, sorted by ID.
pub fn canonical_snapshots(snapshots: Vec<SessionSnapshot>) -> Vec<(String, SessionSnapshot)> {
    let mut winners: HashMap<String, SessionSnapshot> = HashMap::new();
    for snapshot in snapshots {
        let id = session_row_id(
            &snapshot.harness,
            snapshot.session.session_id.as_deref(),
            &snapshot.source.path,
        );
        match winners.get(&id) {
            Some(existing)
                if compare_candidates(
                    &Evidence::from_snapshot(&snapshot),
                    &Evidence::from_snapshot(existing),
                ) != Ordering::Greater => {}
            _ => {
                winners.insert(id, snapshot);
            }
        }
    }
    let mut result: Vec<(String, SessionSnapshot)> = winners.into_iter().collect();
    result.sort_by(|left, right| compare_utf16(&left.0, &right.0));
    result
}

/// `_persistParsedSessions`: bounded transactions at session boundaries.
#[derive(Clone, Copy)]
enum SubmissionProducer {
    Wire,
    LocalParser,
}

pub fn apply_session_batch(
    conn: &Connection,
    snapshots: Vec<SessionSnapshot>,
) -> StoreResult<usize> {
    apply_snapshots(
        conn,
        snapshots,
        HashMap::new(),
        None,
        SubmissionProducer::Wire,
        None,
    )
}

const SMALL_SESSION_ITEMS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaOutcome {
    Applied,
    Stale,
}

/// Compare-and-swap before planning and again under BEGIN IMMEDIATE. No stale
/// delta may mutate contexts, child rows, checkpoint receipts or hub references.
fn delta_current(conn: &Connection, delta: &SessionDelta) -> StoreResult<bool> {
    let snapshot = &delta.snapshot;
    if session_row_id(
        &snapshot.harness,
        snapshot.session.session_id.as_deref(),
        &snapshot.source.path,
    ) != delta.row_id
    {
        return Ok(false);
    }
    let current = conn.prepare_cached(&format!("select exists(select 1 from sessions s join session_parse_checkpoints c on c.session_row_id=s.id where s.id=? and s.harness=? and s.content_hash=? and s.parser_version=? and s.source_file_path=? and s.source_type=? and not ({LEGACY_PREDICATE}) and c.harness=? and c.source_key=? and c.source_file_path=? and c.content_hash=? and s.parse_options_hash=? and c.parse_options_hash=s.parse_options_hash)"))?
        .query_row(params![delta.row_id, snapshot.harness, delta.expected_content_hash, snapshot.session.parser_version, snapshot.source.path, snapshot.source.environment, snapshot.harness, canonical_scan_path(&snapshot.source.path), snapshot.source.path, delta.expected_content_hash, delta.parse_options_hash], |r| r.get::<_, bool>(0))?;
    // Repeated stored tool indexes cannot be synchronized by key. This check
    // precedes every mutation, including context resolution, in both CAS checks.
    let scope = KeyScope::From {
        from: delta.scope.tool_from,
        also: &delta.scope.tool_open,
    };
    let selected = scope.select("tool_calls", "session_id", "tool_index", "1");
    let repeated: bool = conn.prepare_cached(&format!("select exists(select tool_index from ({selected}) group by tool_index having count(*) > 1)"))?
        .query_row(params_from_iter(scope.parameters(&delta.row_id)), |r|r.get(0))?;
    Ok(current
        && !repeated
        && is_current_parser(&snapshot.harness, snapshot.session.parser_version))
}

/// External commits and same-connection writes both invalidate read-only plans.
/// Read this again after BEGIN IMMEDIATE: the lock then fences all other writers.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DeltaRevision {
    external: i64,
    own: u64,
}
impl DeltaRevision {
    fn read(conn: &Connection) -> StoreResult<Self> {
        Ok(Self {
            external: conn.query_row("pragma data_version", [], |r| r.get(0))?,
            own: conn.total_changes(),
        })
    }
}

struct PlannedDelta {
    delta: SessionDelta,
    valid: bool,
    bytes: u64,
    checkpoint: Option<checkpoints::PreparedCheckpoint>,
}

pub fn apply_session_deltas(
    conn: &Connection,
    deltas: Vec<SessionDelta>,
) -> StoreResult<Vec<DeltaOutcome>> {
    apply_deltas_with_metadata(conn, deltas, None)
}

pub(crate) fn apply_deltas_with_metadata(
    conn: &Connection,
    deltas: Vec<SessionDelta>,
    mut metadata: Option<&mut FileMetadata>,
) -> StoreResult<Vec<DeltaOutcome>> {
    debug_assert!(metadata.is_none() || deltas.len() <= 1);
    let _phase = super::write_budget::write_phase("sessions");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    let own_machine: Option<String> = conn
        .query_row(
            "select value from app_metadata where key='machine_id'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(foreign) = deltas
        .iter()
        .filter_map(|d| d.snapshot.machine_id.as_ref())
        .find(|m| Some(*m) != own_machine.as_ref())
    {
        return Err(StoreError::Refused(format!(
            "The records come from another machine ({foreign}); this database only stores its own machine's sessions."
        )));
    }
    let mut outcomes = Vec::with_capacity(deltas.len());
    let mut units = deltas
        .into_iter()
        .map(|delta| {
            let bytes = serde_json::to_vec(&delta.snapshot)
                .map_err(|e| StoreError::Io(std::io::Error::other(e)))?
                .len()
                .saturating_add(delta.checkpoint.as_ref().map_or(0, |c| c.state.len()))
                as u64;
            let checkpoint = if delta.checkpoint_advanced {
                crate::timing::timed("write: prepare delta checkpoint", || {
                    delta
                        .checkpoint
                        .as_ref()
                        .and_then(checkpoints::PreparedCheckpoint::new)
                })
            } else {
                None
            };
            Ok(PlannedDelta {
                delta,
                valid: false,
                bytes,
                checkpoint,
            })
        })
        .collect::<StoreResult<Vec<_>>>()?;
    let revision = std::cell::Cell::new(None);
    super::write_budget::write_planned_admitted(
        conn,
        "sessions",
        || {
            // Reset recovery commits chunks, so finish it before capturing the
            // revision fenced by planning and each admitted transaction.
            hub_client::queue_enabled(conn)?;
            let planned_revision = DeltaRevision::read(conn)?;
            revision.set(Some(planned_revision));
            let lookup = IdentityLookup::for_batch(conn)?;
            for unit in &mut units {
                let delta = &unit.delta;
                unit.valid = delta_current(conn, delta)?
                    && capture_identity_merge(conn, &delta.row_id, &delta.snapshot, lookup)?
                        .is_none();
            }
            // A concurrent commit during planning cannot yield a mixed plan.
            if planned_revision != DeltaRevision::read(conn)? {
                for unit in &mut units {
                    unit.valid = false;
                }
            }
            PLAN_HOOK.with_borrow_mut(|hook| {
                if let Some(hook) = hook {
                    hook(conn);
                }
            });
            Ok(std::mem::take(&mut units))
        },
        |unit| super::write_budget::UnitCost::Small { bytes: unit.bytes },
        |PlannedDelta {
             delta,
             valid: planned,
             bytes,
             checkpoint,
         }| {
            let started = std::time::Instant::now();
            let delta = &delta;
            if !planned
                || revision.get() != Some(DeltaRevision::read(conn)?)
                || !delta_current(conn, delta)?
                || !delta_keys_unique(delta)
            {
                outcomes.push(DeltaOutcome::Stale);
                return Ok(());
            }
            let now = DartDateTime::now().to_iso8601();
            let snapshot = &delta.snapshot;
            check_parser_version(conn, &snapshot.harness)?;
            let resolver = snapshot_resolver(snapshot);
            let rows = SessionContent::build(
                conn,
                snapshot,
                &now,
                &resolver,
                source_type(snapshot),
                SubmissionProducer::LocalParser,
            )?;
            let rest_digest = rows.digest.clone();
            let before = conn.total_changes();
            let message_shape = SessionRows {
                table: "messages",
                session_column: "session_id",
                key: "message_index",
                columns: &MESSAGE_COLUMNS,
                indexed: Some(CONTENT_PLAIN),
                inserted_stamps: &["created_at_db_utc", "updated_at_db_utc"],
                updated_stamps: &["updated_at_db_utc"],
            };
            sync_session_rows_in(
                conn,
                &message_shape,
                &delta.row_id,
                &now,
                &rows.messages,
                KeyScope::From {
                    from: delta.scope.message_from,
                    also: &[],
                },
            )?;
            replace_tool_calls_in(conn, &delta.row_id, snapshot, rows.tool_calls, &delta.scope)?;
            let partitions = sync_usage_events_in(
                conn,
                &delta.row_id,
                &now,
                &rows.usage_events,
                &rows.usage_inputs,
                KeyScope::From {
                    from: delta.scope.usage_from_ordinal,
                    also: &[],
                },
            )?;
            let digest = if before == conn.total_changes() {
                delta.expected_content_hash.clone()
            } else {
                incremental_digest(&delta.expected_content_hash, &rest_digest, &delta.scope)
            };
            let mut totals = delta.closed.clone();
            for message in &snapshot.messages {
                totals.add_message(message);
            }
            for tool in &snapshot.tool_calls {
                totals.add_tool(tool);
            }
            let mut names = delta.tool_names_prefix.clone();
            for (index, tool) in snapshot
                .tool_calls
                .iter()
                .filter(|t| t.tool_index >= delta.tool_prefix_count)
                .enumerate()
            {
                if index > 0 || delta.tool_prefix_count != 0 {
                    names.push(' ');
                }
                names.push_str(&tool.tool_name);
            }
            write_session_fields(
                conn,
                &delta.row_id,
                snapshot,
                &totals,
                names,
                &digest,
                Some(&delta.parse_options_hash),
                &now,
                &resolver,
            )?;
            finish_session_write(
                conn,
                &delta.row_id,
                snapshot,
                &now,
                &active_masks(conn)?,
                None,
                partitions,
            )?;
            if delta.checkpoint_advanced {
                checkpoints::replace_prepared_for_session(
                    conn,
                    &delta.row_id,
                    checkpoint.as_ref(),
                    &digest,
                )?;
                if delta.checkpoint.is_none() {
                    checkpoints::mark_full_parse_due(conn, &delta.row_id, snapshot)?;
                }
            }
            if hub_client::queue_enabled(conn)? {
                hub_client::enqueue_session(
                    conn,
                    &delta.row_id,
                    &snapshot.harness,
                    &snapshot.source.path,
                    &now,
                    false,
                )?;
            }
            if let Some(extra) = metadata.take() {
                extra.try_join(conn, super::write_budget::UnitCost::Small { bytes })?;
            }
            super::write_budget::record_session_unit(started.elapsed());
            super::write_budget::record_session_shape(Some(session_shape(snapshot)));
            super::write_budget::record_prepared_unit(0.0, bytes);
            // Account for this admitted unit's writes without accepting any
            // interleaved external commit between transaction chunks.
            revision.set(revision.get().map(|current| DeltaRevision {
                own: conn.total_changes(),
                ..current
            }));
            outcomes.push(DeltaOutcome::Applied);
            Ok(())
        },
    )?;
    Ok(outcomes)
}

fn delta_keys_unique(delta: &SessionDelta) -> bool {
    fn unique(keys: impl Iterator<Item = i64>) -> bool {
        let mut seen = HashSet::new();
        keys.into_iter().all(|key| seen.insert(key))
    }
    unique(delta.snapshot.messages.iter().map(|m| m.index))
        && unique(delta.snapshot.tool_calls.iter().map(|t| t.tool_index))
        && unique(
            delta
                .snapshot
                .usage_events
                .iter()
                .map(|u| u.source_record_ordinal),
        )
}

fn incremental_digest(old: &str, rest: &str, scope: &DeltaScope) -> String {
    crate::dart::sha256_hex(
        format!(
            "cxv-incremental-v1\n{old}\n{rest}\n{}",
            serde_json::to_string(scope).expect("scope integers")
        )
        .as_bytes(),
    )
}

fn replace_tool_calls_in(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    mut rows: Vec<SessionRow>,
    scope: &DeltaScope,
) -> StoreResult<()> {
    for (tool, (_, values)) in snapshot.tool_calls.iter().zip(&mut rows) {
        let message: Option<i64> = conn.prepare_cached("select id from messages where session_id=? and message_index < ? order by message_index desc limit 1")?.query_row(params![id, tool.message_index], |r| r.get(0)).optional()?;
        values[0] = message.map_or(Value::Null, Value::Integer);
    }
    let shape = SessionRows {
        table: "tool_calls",
        session_column: "session_id",
        key: "tool_index",
        columns: &TOOL_CALL_COLUMNS,
        indexed: Some(OUTPUT_PREVIEW),
        inserted_stamps: &[],
        updated_stamps: &[],
    };
    sync_session_rows_in(
        conn,
        &shape,
        id,
        "",
        &rows,
        KeyScope::From {
            from: scope.tool_from,
            also: &scope.tool_open,
        },
    )?;
    Ok(())
}
const SMALL_SESSION_CONTENT_BYTES: usize = 256 * 1024;

const PREPARE_MAX_BYTES: usize = 64 * 1024 * 1024;
const UNCHANGED_ISOLATE_MS: f64 = 50.0;
const PREDICT_UNIT_MS: f64 = 3.0;
const PREDICT_ITEM_US: f64 = 3.3;

type PlanHook = dyn FnMut(&Connection);
thread_local! {
    static PREPARE_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(PREPARE_MAX_BYTES) };
    static PLAN_HOOK: std::cell::RefCell<Option<Box<PlanHook>>> = const { std::cell::RefCell::new(None) };
    static PREPARED_FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Library-only deterministic plan/lock interleaving and preparation-cap witness.
/// The hook may issue raw fixture SQL, never collector API calls.
#[doc(hidden)]
pub struct SessionPreparationScope {
    limit: usize,
    hook: Option<Box<PlanHook>>,
    fallbacks: usize,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl SessionPreparationScope {
    pub fn enter(limit: Option<usize>, hook: impl FnMut(&Connection) + 'static) -> Self {
        Self {
            limit: PREPARE_LIMIT.with(|value| value.replace(limit.unwrap_or(PREPARE_MAX_BYTES))),
            hook: PLAN_HOOK.with_borrow_mut(|value| value.replace(Box::new(hook))),
            fallbacks: PREPARED_FALLBACKS.with(|value| value.replace(0)),
            _thread: std::marker::PhantomData,
        }
    }
    pub fn fallbacks(&self) -> usize {
        PREPARED_FALLBACKS.with(std::cell::Cell::get)
    }
}
impl Drop for SessionPreparationScope {
    fn drop(&mut self) {
        PREPARE_LIMIT.with(|value| value.set(self.limit));
        PLAN_HOOK.with_borrow_mut(|value| *value = self.hook.take());
        PREPARED_FALLBACKS.with(|value| value.set(self.fallbacks));
    }
}

struct PreparedSession {
    id: String,
    snapshot: SessionSnapshot,
    resume: Option<CheckpointRecord>,
    parse_options_hash: Option<String>,
    shape: super::write_budget::SessionWriteShape,
    content: Option<PreparedContent>,
    candidates: Vec<String>,
    predicted_ms: f64,
    write_bytes: u64,
    cost: super::write_budget::UnitCost,
}

struct PreparedContent {
    rows: Option<SessionContent>,
    hasher: Sha256,
    resolution: UsageResolution,
    planned_ids: Vec<i64>,
    digest: String,
}

fn row_bytes(rows: &[SessionRow]) -> usize {
    rows.iter()
        .flat_map(|(_, values)| values)
        .map(|value| match value {
            Value::Text(value) => value.len(),
            Value::Blob(value) => value.len(),
            _ => 0,
        })
        .sum()
}

fn session_shape(snapshot: &SessionSnapshot) -> super::write_budget::SessionWriteShape {
    super::write_budget::SessionWriteShape {
        messages: snapshot.messages.len(),
        tool_calls: snapshot.tool_calls.len(),
        source_bytes: snapshot.source.size,
        content_bytes: snapshot
            .messages
            .iter()
            .map(|message| message.content_plain.len())
            .sum(),
    }
}

fn session_unit_cost(
    shape: super::write_budget::SessionWriteShape,
    merges: bool,
    unchanged: bool,
    predicted_ms: f64,
    write_bytes: u64,
) -> super::write_budget::UnitCost {
    if merges
        || if unchanged {
            predicted_ms > UNCHANGED_ISOLATE_MS
        } else {
            shape.messages.saturating_add(shape.tool_calls) > SMALL_SESSION_ITEMS
                || shape.content_bytes > SMALL_SESSION_CONTENT_BYTES
        }
    {
        super::write_budget::UnitCost::Isolated
    } else {
        super::write_budget::UnitCost::Small { bytes: write_bytes }
    }
}

/// Snapshot-only work precedes the lease, overlapping its mandatory gap.
fn prepare_sessions(
    snapshots: Vec<SessionSnapshot>,
    producer: SubmissionProducer,
) -> StoreResult<Vec<PreparedSession>> {
    let limit = PREPARE_LIMIT.with(std::cell::Cell::get);
    let mut bytes = 0usize;
    let mut stopped = false;
    let mut units = Vec::new();
    for (id, snapshot) in canonical_snapshots(snapshots) {
        let shape = session_shape(&snapshot);
        let mut content = None;
        if !stopped {
            let rows = SessionContent::snapshot_rows(&snapshot, producer);
            let size = row_bytes(&rows.messages).saturating_add(row_bytes(&rows.tool_calls));
            if bytes.saturating_add(size) <= limit {
                bytes += size;
                let mut hasher = Sha256::new();
                digest_tables(
                    &mut hasher,
                    &[
                        ("messages", &rows.messages),
                        ("tool_calls", &rows.tool_calls),
                    ],
                );
                content = Some(PreparedContent {
                    rows: Some(rows),
                    hasher,
                    resolution: UsageResolution::default(),
                    planned_ids: Vec::new(),
                    digest: String::new(),
                });
            } else {
                stopped = true;
            }
        }
        units.push(PreparedSession {
            id,
            snapshot,
            resume: None,
            parse_options_hash: None,
            shape,
            content,
            candidates: Vec::new(),
            predicted_ms: 0.0,
            write_bytes: 0,
            cost: super::write_budget::UnitCost::Isolated,
        });
    }
    Ok(units)
}

/// Store snapshots and resume receipts from the in-process parser paths.
pub fn apply_session_batch_with_checkpoints(
    conn: &Connection,
    snapshots: Vec<SessionSnapshot>,
    records: HashMap<String, CheckpointRecord>,
    parse_options: Option<crate::resume::CheckpointOptions>,
) -> StoreResult<usize> {
    apply_local_snapshots(conn, snapshots, records, parse_options, None)
}

pub(crate) fn apply_local_snapshots(
    conn: &Connection,
    snapshots: Vec<SessionSnapshot>,
    records: HashMap<String, CheckpointRecord>,
    parse_options: Option<crate::resume::CheckpointOptions>,
    metadata: Option<&mut FileMetadata>,
) -> StoreResult<usize> {
    apply_snapshots(
        conn,
        snapshots,
        records,
        parse_options,
        SubmissionProducer::LocalParser,
        metadata,
    )
}

fn apply_snapshots(
    conn: &Connection,
    snapshots: Vec<SessionSnapshot>,
    mut records: HashMap<String, CheckpointRecord>,
    parse_options: Option<crate::resume::CheckpointOptions>,
    producer: SubmissionProducer,
    mut metadata: Option<&mut FileMetadata>,
) -> StoreResult<usize> {
    debug_assert!(metadata.is_none() || snapshots.len() == 1);
    let _phase = super::write_budget::write_phase("sessions");
    // Every original snapshot is validated: canonicalization in preparation
    // drops superseded snapshots, which may come from another machine.
    let machines: Vec<String> = snapshots
        .iter()
        .filter_map(|snapshot| snapshot.machine_id.clone())
        .collect();
    let preparation_started = crate::timing::enabled().then(std::time::Instant::now);
    let mut units = crate::timing::timed("write: prepare snapshots", || {
        prepare_sessions(snapshots, producer)
    })?;
    let parse_options_hash = parse_options.map(crate::resume::CheckpointOptions::digest);
    for unit in &mut units {
        unit.parse_options_hash = parse_options_hash.clone();
        unit.resume = records.remove(&unit.snapshot.source.path);
    }
    if let Some(started) = preparation_started {
        eprintln!(
            "write_prepare phase=sessions units={} elapsed_ms={:.6}",
            units.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    let own_machine: Option<String> = conn
        .query_row(
            "select value from app_metadata where key = 'machine_id'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(foreign) = machines
        .iter()
        .find(|machine| Some(*machine) != own_machine.as_ref())
    {
        // Local session IDs are not namespaced by machine, so accepting the
        // record would relabel another machine's history as this one's.
        return Err(StoreError::Refused(format!(
            "The records come from another machine ({foreign}); this database only stores its own machine's sessions."
        )));
    }
    let count = units.len();
    let now = DartDateTime::now().to_iso8601();
    let mut transaction_masks = None;
    super::write_budget::write_planned_admitted(
        conn,
        "sessions",
        || {
            // Recover durable hub resets under the collector lease, before BEGIN.
            // The queue check inside apply remains the transaction fence.
            hub_client::queue_enabled(conn)?;
            crate::timing::timed("write: plan prepared", || {
                let lookup = IdentityLookup::for_batch(conn)?;
                let limit = PREPARE_LIMIT.with(std::cell::Cell::get);
                let mut retained = units
                    .iter()
                    .map(|unit| {
                        unit.content
                            .as_ref()
                            .and_then(|content| content.rows.as_ref())
                            .map_or(0, |rows| {
                                row_bytes(&rows.messages) + row_bytes(&rows.tool_calls)
                            })
                    })
                    .sum::<usize>();
                for unit in &mut units {
                    let snapshot = &unit.snapshot;
                    unit.candidates = capture_identity_merge(conn, &unit.id, snapshot, lookup)?
                        .map(|merge| merge.alternate_ids)
                        .unwrap_or_default();
                    unit.candidates.push(unit.id.clone());
                    let mut unchanged = false;
                    if let Some(mut prepared) = unit.content.take() {
                        let resolver = snapshot_resolver(snapshot);
                        prepared.resolution =
                            usage_resolution_steps(snapshot, &resolver, source_type(snapshot));
                        let planned = if unit.candidates.len() == 1 {
                            planned_usage_ids(conn, &prepared.resolution)?
                        } else {
                            None
                        };
                        if let Some(ids) = planned {
                            let (events, inputs) =
                                usage_rows_from(snapshot, &prepared.resolution, &ids);
                            let usage_bytes = row_bytes(&events) + row_bytes(&inputs);
                            if retained.saturating_add(usage_bytes) <= limit {
                                retained += usage_bytes;
                                digest_tables(
                                    &mut prepared.hasher,
                                    &[("usage_events", &events), ("usage_event_inputs", &inputs)],
                                );
                                prepared.digest = digest_hex(prepared.hasher.clone());
                                prepared.planned_ids = ids;
                                let stored: Option<String> = conn
                                    .prepare_cached(
                                        "select content_hash from sessions where id = ?",
                                    )?
                                    .query_row([&unit.id], |row| row.get(0))
                                    .optional()?
                                    .flatten();
                                unchanged = stored.as_deref() == Some(prepared.digest.as_str());
                                if unchanged {
                                    let rows = prepared.rows.take().expect("phase A rows");
                                    retained -= row_bytes(&rows.messages)
                                        + row_bytes(&rows.tool_calls)
                                        + usage_bytes;
                                } else {
                                    let rows = prepared.rows.as_mut().expect("phase A rows");
                                    rows.usage_events = events;
                                    rows.usage_inputs = inputs;
                                    rows.digest = prepared.digest.clone();
                                }
                                unit.content = Some(prepared);
                            } else if let Some(rows) = prepared.rows.take() {
                                retained -= row_bytes(&rows.messages) + row_bytes(&rows.tool_calls);
                            }
                        } else if let Some(rows) = prepared.rows.take() {
                            retained -= row_bytes(&rows.messages) + row_bytes(&rows.tool_calls);
                        }
                    }
                    unit.write_bytes = if unchanged {
                        0
                    } else {
                        unit.shape.content_bytes as u64
                    };
                    unit.write_bytes = unit
                        .write_bytes
                        .saturating_add(unit.resume.as_ref().map_or(0, |cp| cp.state.len() as u64));
                    unit.predicted_ms = if unchanged {
                        PREDICT_UNIT_MS
                            + PREDICT_ITEM_US * (unit.shape.messages + unit.shape.tool_calls) as f64
                                / 1000.0
                    } else {
                        0.0
                    };
                    unit.cost = session_unit_cost(
                        unit.shape,
                        unit.candidates.len() > 1,
                        unchanged,
                        unit.predicted_ms,
                        unit.write_bytes,
                    );
                }
                if let Some(mut hook) = PLAN_HOOK.with_borrow_mut(Option::take) {
                    hook(conn);
                    PLAN_HOOK.with_borrow_mut(|value| *value = Some(hook));
                }
                Ok(units)
            })
        },
        |unit| unit.cost,
        |unit| {
            let start = std::time::Instant::now();
            let transaction = super::write_budget::transaction_started(conn);
            if transaction.is_none()
                || transaction_masks
                    .as_ref()
                    .is_none_or(|(previous, _)| *previous != transaction)
            {
                transaction_masks = Some((transaction, active_masks(conn)?));
            }
            let PreparedSession {
                id,
                snapshot,
                shape,
                content,
                resume,
                parse_options_hash,
                candidates,
                predicted_ms,
                write_bytes,
                ..
            } = unit;
            check_parser_version(conn, &snapshot.harness)?;
            if matches!(producer, SubmissionProducer::Wire)
                && redundant_replay(conn, &id, &snapshot, &candidates)?
            {
                return Ok(());
            }
            // An append can reveal an agent ID after the prefix was indexed
            // under the parent ID. Withdraw only that file's earlier launch
            // inference. A real parent transcript at another path is unrelated.
            if matches!(producer, SubmissionProducer::LocalParser)
                && snapshot.harness == "claude"
                && snapshot.session.thread_source.as_deref() == Some("subagent")
                && let Some(parent) = snapshot.session.parent_thread_id.as_deref()
            {
                let parent_id = session_row_id("claude", Some(parent), &snapshot.source.path);
                let path: Option<String> = conn
                    .prepare_cached(
                        "select source_file_path from sessions
                         where id = ? and source_type = ? and launch_marker is not null",
                    )?
                    .query_row(params![parent_id, snapshot.source.environment], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if let Some(path) = path.filter(|path| same_source_path(path, &snapshot)) {
                    conn.execute(
                        "update sessions set launch_marker = null where id = ?",
                        [&parent_id],
                    )?;
                    if hub_client::queue_enabled(conn)? {
                        hub_client::enqueue_session(
                            conn, &parent_id, "claude", &path, &now, false,
                        )?;
                    }
                }
            }
            let resolver = snapshot_resolver(&snapshot);
            let replaced = crate::timing::timed("write: session total", || {
                upsert_session(
                    conn,
                    &id,
                    &snapshot,
                    &now,
                    &resolver,
                    SessionApplyContext {
                        lookup: IdentityLookup::Planned(&candidates),
                        prepared: content,
                        producer,
                        parse_options_hash: parse_options_hash.as_deref(),
                        masks: &transaction_masks.as_ref().expect("transaction masks").1,
                    },
                )
            })?;
            if let Some(digest) = replaced {
                let legacy: bool = conn.query_row(
                    &format!("select ({LEGACY_PREDICATE}) from sessions where id = ?"),
                    [&id],
                    |r| r.get(0),
                )?;
                let settled_without_blob = !legacy
                    && resume.is_none()
                    && snapshot.source.status == "changed_pending_parse"
                    && conn.query_row(
                        "select exists(select 1 from session_parse_checkpoints where session_row_id=?)",
                        [&id],
                        |row| row.get::<_, bool>(0),
                    )?;
                checkpoints::replace_for_session(
                    conn,
                    &id,
                    resume.as_ref().filter(|_| !legacy),
                    &digest,
                )?;
                if settled_without_blob {
                    checkpoints::mark_full_parse_settled(conn, &id, &snapshot)?;
                }
            }
            if hub_client::queue_enabled(conn)? {
                hub_client::enqueue_session(
                    conn,
                    &id,
                    &snapshot.harness,
                    &snapshot.source.path,
                    &now,
                    false,
                )?;
            }
            if let Some(extra) = metadata.take() {
                extra.try_join(conn, unit.cost)?;
            }
            let elapsed = start.elapsed();
            super::write_budget::record_session_unit(elapsed);
            super::write_budget::record_session_shape(Some(shape));
            super::write_budget::record_prepared_unit(predicted_ms, write_bytes);
            if crate::timing::enabled() {
                eprintln!(
                    "write_unit phase=sessions predicted_ms={predicted_ms:.6} measured_ms={:.6} items={} envelope_bytes={}",
                    elapsed.as_secs_f64() * 1000.0,
                    shape.messages + shape.tool_calls,
                    write_bytes.saturating_sub(if predicted_ms > 0.0 {
                        0
                    } else {
                        shape.content_bytes as u64
                    })
                );
            }
            Ok(())
        },
    )?;
    Ok(count)
}

fn iso_or_null(value: Option<&str>) -> Option<String> {
    parse_time(value).map(DartDateTime::to_iso8601)
}

fn clean_display_title(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let trimmed = trim(value);
    if trimmed.is_empty() || to_lower(trimmed).starts_with("# agents.md") {
        return String::new();
    }
    trimmed.to_owned()
}

fn clean_display_summary(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let trimmed = trim(value);
    if trimmed.is_empty() || to_lower(trimmed) == "auto" {
        return String::new();
    }
    trimmed.to_owned()
}

/// Decide inside the write transaction, before merging identities, removing
/// checkpoints or queueing a path-only key that has no stored session.
fn redundant_replay(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    candidates: &[String],
) -> StoreResult<bool> {
    let source = &snapshot.source;
    let anonymous = snapshot
        .session
        .session_id
        .as_deref()
        .is_none_or(|s| trim(s).is_empty());
    // With no native ID the computed key can differ from the stored one.
    // Otherwise limit the lookup to the indexed keys this write can replace.
    let mut stmt = conn.prepare_cached(if anonymous {
        "select source_file_path, modified_utc, id, parser_version from sessions
         where harness=?1 and source_type=?2 and file_size=?3
           and (message_count > ?4 or id <> ?5)"
    } else {
        // Drive the join from the small candidate list. With IN, SQLite
        // can scan every session of the same source type under the lock.
        "select s.source_file_path, s.modified_utc, s.id, s.parser_version
         from json_each(?5) as candidate cross join sessions as s
         where s.id=candidate.value and s.harness=?1 and s.source_type=?2
           and s.file_size=?3 and s.message_count > ?4"
    })?;
    let keys = if anonymous {
        id.to_owned()
    } else {
        serde_json::to_string(candidates).expect("identity IDs serialize")
    };
    let mut rows = stmt.query(params![
        snapshot.harness,
        source.environment,
        source.size as i64,
        snapshot.messages.len() as i64,
        keys
    ])?;
    let sensitive = physical_paths_are_case_sensitive(source_type(snapshot));
    while let Some(row) = rows.next()? {
        let stored_version = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
        let parser = &snapshot.session;
        // A missing ID cannot establish a different owner for the same file.
        // A scanner count must cover the whole array even on parser upgrades.
        let complete = match parser.parsed_message_count {
            Some(count) => {
                count == snapshot.messages.len() as i64 && parser.parser_version >= stored_version
            }
            None => parser.parser_version > stored_version,
        };
        if complete && (!anonymous || row.get::<_, String>(2)? == id) {
            continue;
        }
        let stored_path: String = row.get(0)?;
        let timestamp: Option<String> = row.get(1)?;
        if normalize_identity_path(&stored_path, sensitive)
            == normalize_identity_path(&source.path, sensitive)
            && timestamp.is_some_and(|t| {
                t == source.modified_utc
                    || parse_time(Some(&t))
                        .is_some_and(|time| Some(time) == parse_time(Some(&source.modified_utc)))
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn candidate_should_replace(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
) -> StoreResult<bool> {
    let existing = conn
        .prepare_cached(
            "select source_type, source_file_path, source_state, parse_status,
                    coalesce(last_message_at_utc, started_at_utc) as last_evidence_utc,
                    modified_utc, file_size
             from sessions where id = ?",
        )?
        .query_row([id], |row| {
            Ok(Evidence {
                source_type: row
                    .get::<_, Option<String>>(0)?
                    .as_deref()
                    .and_then(SourceType::from_wire)
                    .unwrap_or(SourceType::Windows),
                source_path: row.get(1)?,
                source_state: normalize_state(row.get::<_, Option<String>>(2)?.as_deref())
                    .to_owned(),
                is_valid_parse: row.get::<_, Option<String>>(3)?.as_deref() == Some("available"),
                last_evidence_utc: parse_time(row.get::<_, Option<String>>(4)?.as_deref()),
                modified_utc: parse_time(row.get::<_, Option<String>>(5)?.as_deref()),
                file_size: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
            })
        })
        .optional()?;
    Ok(match existing {
        None => true,
        // A new parse of the file the row came from always replaces it: a
        // newer parser may drop trailing records, so the reparse can end
        // earlier than the stored row. The evidence ranking only chooses
        // between different copies of a session.
        Some(existing) if same_source_file(&existing, snapshot) => true,
        Some(existing) => {
            compare_candidates(&Evidence::from_snapshot(snapshot), &existing) != Ordering::Less
        }
    })
}

fn same_source_file(existing: &Evidence, snapshot: &SessionSnapshot) -> bool {
    existing.source_type == source_type(snapshot)
        && same_source_path(&existing.source_path, snapshot)
}

fn same_source_path(path: &str, snapshot: &SessionSnapshot) -> bool {
    if physical_paths_are_case_sensitive(source_type(snapshot)) {
        path == snapshot.source.path
    } else {
        to_lower(path) == to_lower(&snapshot.source.path)
    }
}

fn encode_membership(values: &[String]) -> String {
    if values.is_empty() {
        String::new()
    } else {
        format!("|{}|", values.join("|"))
    }
}

struct SessionApplyContext<'a> {
    lookup: IdentityLookup<'a>,
    prepared: Option<PreparedContent>,
    producer: SubmissionProducer,
    masks: &'a [ProjectMask],
    parse_options_hash: Option<&'a str>,
}

/// `_upsertParsedSession`.
fn upsert_session(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    now: &str,
    resolver: &ProjectResolver,
    context: SessionApplyContext<'_>,
) -> StoreResult<Option<String>> {
    let SessionApplyContext {
        lookup,
        prepared,
        producer,
        masks,
        parse_options_hash,
    } = context;
    let session = &snapshot.session;
    let identity_merge = crate::timing::timed("write: identity capture", || {
        capture_identity_merge(conn, id, snapshot, lookup)
    })?;
    if !crate::timing::timed("write: replace decision", || {
        candidate_should_replace(conn, id, snapshot)
    })? {
        if let Some(merge) = identity_merge {
            apply_identity_merge(conn, id, &merge)?;
            let (affected, _, changed) = reconcile_affected_legacy_usage(
                conn,
                &snapshot.harness,
                id,
                session.session_id.as_deref(),
            )?;
            replace_daily_projections(conn, &affected, None)?;
            if !changed.is_empty() && hub_client::queue_enabled(conn)? {
                for changed_id in changed.iter().filter(|changed| changed.as_str() != id) {
                    if let Some(header) = crate::hub_snapshot::build(
                        conn,
                        changed_id,
                        crate::hub_snapshot::Children::Omit,
                    )? {
                        hub_client::enqueue_session(
                            conn,
                            changed_id,
                            &header.harness,
                            &header.source.path,
                            now,
                            true,
                        )?;
                    }
                }
            }
        }
        return Ok(None);
    }
    let source_type = source_type(snapshot);
    let stored_digest: Option<String> = conn
        .prepare_cached("select content_hash from sessions where id = ?")?
        .query_row([id], |row| row.get(0))
        .optional()?
        .flatten();
    let content = crate::timing::timed("write: content rows", || match prepared {
        Some(prepared) => prepared.apply(
            conn,
            snapshot,
            now,
            stored_digest.as_deref(),
            identity_merge.is_some(),
            producer,
        ),
        None => SessionContent::build(conn, snapshot, now, resolver, source_type, producer),
    })?;
    write_session_fields(
        conn,
        id,
        snapshot,
        &SessionTotals::from_rows(&snapshot.messages, &snapshot.tool_calls),
        snapshot
            .tool_calls
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        &content.digest,
        parse_options_hash,
        now,
        resolver,
    )?;
    // While the stored digest matches, the stored rows already equal this
    // parse's rows, and reading them back to compare is skipped.
    let unchanged =
        identity_merge.is_none() && stored_digest.as_deref() == Some(content.digest.as_str());
    let partitions = if unchanged {
        Some(Vec::new())
    } else {
        crate::timing::timed("write: messages", || {
            replace_messages(conn, id, &content.messages, now)
        })?;
        crate::timing::timed("write: tool calls", || {
            replace_tool_calls(conn, id, snapshot, content.tool_calls)
        })?;
        crate::timing::timed("write: usage events", || {
            sync_usage_events(conn, id, now, &content.usage_events, &content.usage_inputs)
        })?
    };
    // A merged identity may change this session's usage beyond the events
    // that changed here: rebuild all of its days.
    let partitions = partitions.filter(|_| identity_merge.is_none());
    finish_session_write(conn, id, snapshot, now, masks, identity_merge, partitions)?;
    Ok(Some(content.digest))
}

#[allow(clippy::too_many_arguments)]
fn write_session_fields(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    totals: &SessionTotals,
    tool_names: String,
    digest: &str,
    parse_options_hash: Option<&str>,
    now: &str,
    resolver: &ProjectResolver,
) -> StoreResult<()> {
    let session = &snapshot.session;
    let source_type = source_type(snapshot);
    let resolved_thread_name = session
        .thread_name
        .as_deref()
        .map(trim)
        .unwrap_or("")
        .to_owned();
    let has_errors = totals.has_error_rows;
    let resolved =
        resolver.resolve_marked(session.working_directory_display.as_deref(), source_type);
    let project_refined = resolved.as_ref().is_some_and(|(_, hinted)| *hinted);
    let auto_project = resolved.map(|(name, _)| name);
    let detected_project_id = match &auto_project {
        Some(name) => Some(upsert_auto_project(conn, name, now)?),
        None => None,
    };
    let (user_tokens, assistant_tokens, tool_tokens) = totals.token_buckets(session.usage);
    let usage = Usage::from(session.usage);
    crate::timing::timed("write: search document", || {
        upsert_search_document(
            conn,
            &SearchDocument {
                id,
                source_type: source_type.wire_name(),
                source_file_path: &snapshot.source.path,
                display_path: &snapshot.source.display_path,
                platform_path: &snapshot.source.platform_path,
                title: clean_display_title(session.title.as_deref()),
                summary: clean_display_summary(session.summary.as_deref()),
                thread_name: &resolved_thread_name,
                tool_names,
                normalized_path_keys: snapshot.source.normalized_path_keys.join(" "),
                started_at_utc: iso_or_null(session.started_at_utc.as_deref()),
                last_message_at_utc: iso_or_null(session.last_message_at_utc.as_deref()),
                models_used: &session.models,
                scan_status: &snapshot.source.status,
                has_code_blocks: totals.has_code_blocks,
                has_tool_calls: totals.tool_calls > 0,
                has_errors,
                total_tokens: usage.total_tokens(),
                project_name: auto_project.as_deref().unwrap_or(""),
            },
        )
    })?;
    let modified_utc = DartDateTime::try_parse(&snapshot.source.modified_utc)
        .map(DartDateTime::to_iso8601)
        .unwrap_or_else(|| snapshot.source.modified_utc.clone());
    conn.prepare_cached(
        "update sessions set
           session_id = ?, thread_name = ?, thread_source = ?, parent_thread_id = ?,
           forked_from_id = ?, history_base_thread_id = ?, history_base_end_ordinal = ?,
           history_base_end_byte_offset = ?, subagent_history_start_ordinal = ?,
           usage_projection_status = ?, agent_nickname = ?, agent_role = ?, subagent_depth = ?,
           source_file_unc_path = ?, source_state = ?, working_directory_display = ?,
           working_directory_platform = ?, working_directory_unc = ?, file_size = ?,
           modified_utc = ?, content_hash = ?, parser_version = ?, message_count = ?,
           user_message_count = ?, assistant_message_count = ?, tool_call_count = ?,
           input_tokens = ?, output_tokens = ?, cached_input_tokens = ?,
           user_message_tokens = ?, assistant_response_tokens = ?, tool_call_tokens = ?,
           detected_project_id = ?, project_refined = ?, last_scanned_utc = ?, last_parsed_utc = ?,
           harness = ?, machine_id = coalesce(?, machine_id),
           cache_write_input_tokens = ?, reasoning_output_tokens = ?, project_hints_json = ?, parse_options_hash = ?,
           launch_marker = ?, launch_originator = ?
         where id = ?",
    )?
    .execute(params![
        session.session_id,
        resolved_thread_name,
        session.thread_source,
        session.parent_thread_id,
        session.forked_from_id,
        session.history_base_thread_id,
        session.history_base_end_ordinal_exclusive,
        session.history_base_end_byte_offset,
        session.subagent_history_start_ordinal,
        session.usage_projection_status,
        session.agent_nickname,
        session.agent_role,
        session.subagent_depth,
        snapshot.source.unc_path,
        snapshot.source.state,
        session.working_directory_display,
        session.working_directory_platform,
        session.working_directory_unc,
        snapshot.source.size as i64,
        modified_utc,
        digest,
        session.parser_version,
        totals.messages,
        totals.user_messages,
        totals.assistant_messages,
        totals.tool_calls,
        usage.input_tokens,
        usage.output_tokens,
        usage.cached_input_tokens,
        user_tokens,
        assistant_tokens,
        tool_tokens,
        detected_project_id,
        project_refined,
        now,
        now,
        snapshot.harness,
        snapshot.machine_id,
        usage.cache_write_input_tokens,
        usage.reasoning_output_tokens,
        serde_json::to_string(&snapshot.project_hints)
            .map_err(|e| StoreError::Io(std::io::Error::other(e)))?,
        parse_options_hash,
        session.launch_marker,
        session.launch_originator,
        id,
    ])?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_session_write(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    now: &str,
    masks: &[ProjectMask],
    identity_merge: Option<IdentityMerge>,
    partitions: ChangedPartitions,
) -> StoreResult<()> {
    let session = &snapshot.session;
    crate::timing::timed("write: source extras", || {
        replace_source_extras(conn, id, snapshot, now)
    })?;
    if let Some(merge) = identity_merge {
        apply_identity_merge(conn, id, &merge)?;
    }
    crate::timing::timed("write: project refresh", || {
        refresh_session_project_with_masks(conn, id, masks)
    })?;
    let (affected, rescoped, changed) = crate::timing::timed("write: legacy usage", || {
        reconcile_affected_legacy_usage(conn, &snapshot.harness, id, session.session_id.as_deref())
    })?;
    // Rescoped inherited usage changes this session's days beyond the events
    // that changed here: rebuild all of them.
    let partitions = partitions.filter(|_| !rescoped);
    crate::timing::timed("write: daily projections", || {
        replace_daily_projections(
            conn,
            &affected,
            Some(WrittenSession {
                id,
                partitions: partitions.as_deref(),
            }),
        )
    })?;
    if !changed.is_empty() && hub_client::queue_enabled(conn)? {
        for changed_id in changed.iter().filter(|changed| changed.as_str() != id) {
            if let Some(header) =
                crate::hub_snapshot::build(conn, changed_id, crate::hub_snapshot::Children::Omit)?
            {
                hub_client::enqueue_session(
                    conn,
                    changed_id,
                    &header.harness,
                    &header.source.path,
                    now,
                    true,
                )?;
            }
        }
    }
    Ok(())
}

struct SearchDocument<'a> {
    id: &'a str,
    source_type: &'a str,
    source_file_path: &'a str,
    display_path: &'a str,
    platform_path: &'a str,
    title: String,
    summary: String,
    thread_name: &'a str,
    tool_names: String,
    normalized_path_keys: String,
    started_at_utc: Option<String>,
    last_message_at_utc: Option<String>,
    models_used: &'a [String],
    scan_status: &'a str,
    has_code_blocks: bool,
    has_tool_calls: bool,
    has_errors: bool,
    total_tokens: Option<i64>,
    project_name: &'a str,
}

/// `SessionSearchIndex.upsert`.
fn upsert_search_document(conn: &Connection, document: &SearchDocument<'_>) -> StoreResult<()> {
    let now = DartDateTime::now().to_iso8601();
    let existing_project: Option<Option<String>> = conn
        .prepare_cached("select project_name_snapshot from sessions where id = ?")?
        .query_row([document.id], |row| row.get(0))
        .optional()?;
    let existing_tags: Option<Vec<String>> = match existing_project {
        None => None,
        Some(_) => {
            let mut statement = conn.prepare_cached(
                "select t.name from session_tags st join tags t on t.id = st.tag_id
                 where st.session_id = ? order by t.name",
            )?;
            let names = statement
                .query_map([document.id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Some(names)
        }
    };
    conn.prepare_cached(
        "insert into sessions (
           id, source_type, source_file_path, display_path, platform_path, scan_status,
           parse_status, started_at_utc, last_message_at_utc, title, summary, thread_name,
           has_code_blocks, has_tool_calls, has_errors, total_tokens, model_primary,
           models_used, project_name_snapshot, is_pinned, is_archived, created_at_utc,
           updated_at_utc
         ) values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         on conflict(id) do update set
           source_type = excluded.source_type,
           source_file_path = excluded.source_file_path,
           display_path = excluded.display_path,
           platform_path = excluded.platform_path,
           scan_status = excluded.scan_status,
           parse_status = excluded.parse_status,
           started_at_utc = excluded.started_at_utc,
           last_message_at_utc = excluded.last_message_at_utc,
           title = excluded.title,
           summary = excluded.summary,
           thread_name = excluded.thread_name,
           has_code_blocks = excluded.has_code_blocks,
           has_tool_calls = excluded.has_tool_calls,
           has_errors = excluded.has_errors,
           total_tokens = excluded.total_tokens,
           model_primary = excluded.model_primary,
           models_used = excluded.models_used,
           updated_at_utc = excluded.updated_at_utc",
    )?
    .execute(params![
        document.id,
        document.source_type,
        document.source_file_path,
        document.display_path,
        document.platform_path,
        document.scan_status,
        "available",
        document.started_at_utc,
        document.last_message_at_utc,
        document.title,
        document.summary,
        (!document.thread_name.is_empty()).then_some(document.thread_name),
        document.has_code_blocks,
        document.has_tool_calls,
        document.has_errors,
        document.total_tokens,
        document.models_used.first(),
        encode_membership(document.models_used),
        (!document.project_name.is_empty()).then_some(document.project_name),
        false,
        false,
        now,
        now,
    ])?;
    let rowid: i64 = conn
        .prepare_cached("select rowid from sessions where id = ?")?
        .query_row([document.id], |row| row.get(0))?;
    let fts_project = match &existing_project {
        Some(project) => project.clone().unwrap_or_default(),
        None => document.project_name.to_owned(),
    };
    let fts_tags = existing_tags.unwrap_or_default().join(" ");
    let desired_fts = [
        document.title.as_str(),
        document.summary.as_str(),
        document.tool_names.as_str(),
        document.display_path,
        document.normalized_path_keys.as_str(),
        fts_project.as_str(),
        fts_tags.as_str(),
    ];
    let stored_fts: Option<Vec<Option<String>>> = conn
        .prepare_cached(
            "select title, summary, tool_names, display_path, normalized_path_keys,
                project_name, tags from session_search where rowid = ?",
        )?
        .query_row([rowid], |row| {
            (0..desired_fts.len())
                .map(|column| row.get(column))
                .collect()
        })
        .optional()?;
    let desired_keys: HashSet<&str> = document
        .normalized_path_keys
        .split(' ')
        .map(trim)
        .filter(|key| !key.is_empty())
        .collect();
    let stored_keys: HashSet<String> = conn
        .prepare_cached("select path_key from session_path_keys where session_id = ?")?
        .query_map([document.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let search_equal = stored_fts.as_ref().is_some_and(|stored| {
        stored
            .iter()
            .map(|value| value.as_deref())
            .eq(desired_fts.iter().copied().map(Some))
    });
    let keys_equal = stored_keys.len() == desired_keys.len()
        && desired_keys.iter().all(|key| stored_keys.contains(*key));
    if !search_equal || !keys_equal {
        conn.prepare_cached("delete from session_path_keys where session_id = ?")?
            .execute([document.id])?;
        // Preserve the original insertion order when a rewrite is required.
        for path_key in document.normalized_path_keys.split(' ') {
            let key = trim(path_key);
            if key.is_empty() {
                continue;
            }
            conn.prepare_cached(
                "insert or ignore into session_path_keys (session_id, path_key) values (?, ?)",
            )?
            .execute(params![document.id, key])?;
        }
        conn.prepare_cached("delete from session_search where rowid = ?")?
            .execute([rowid])?;
        conn.prepare_cached(
            "insert into session_search (rowid, title, summary, tool_names, display_path,
               normalized_path_keys, project_name, tags) values (?, ?, ?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![
            rowid,
            document.title,
            document.summary,
            document.tool_names,
            document.display_path,
            document.normalized_path_keys,
            fts_project,
            fts_tags,
        ])?;
    }
    if existing_project.is_none() {
        conn.prepare_cached("delete from session_tags where session_id = ?")?
            .execute([document.id])?;
    }
    Ok(())
}

/// The stored message columns a snapshot sets, in this order.
const MESSAGE_COLUMNS: [&str; 21] = [
    "author_type",
    "created_at_utc",
    "first_line",
    "content_plain",
    "content_preview",
    "content_truncated",
    "token_input",
    "token_output",
    "token_cached",
    "token_total",
    "model",
    "has_tool_calls",
    "has_error",
    "raw_type",
    "token_cache_write",
    "token_reasoning",
    "turn_trigger",
    "submission_evidence",
    "claude_prompt_shape",
    "claude_native_metadata",
    "provenance_producer",
];
const CONTENT_PLAIN: usize = 3;

fn message_values(message: &MessageRecord, producer: SubmissionProducer) -> Vec<Value> {
    let usage = Usage::from(message.usage);
    let flag = |value: bool| Value::Integer(i64::from(value));
    let text = |value: Option<String>| value.map_or(Value::Null, Value::Text);
    let number = |value: Option<i64>| value.map_or(Value::Null, Value::Integer);
    vec![
        Value::Text(message.author().name().to_owned()),
        text(iso_or_null(message.created_at_utc.as_deref())),
        Value::Text(message.first_line.clone()),
        Value::Text(message.content_plain.clone()),
        Value::Text(message.content_preview.clone()),
        flag(message.content_truncated),
        number(usage.input_tokens),
        number(usage.output_tokens),
        number(usage.cached_input_tokens),
        number(usage.total_tokens()),
        text(message.model.clone()),
        flag(message.has_tool_calls),
        flag(message.has_error),
        text(message.raw_type.clone()),
        number(usage.cache_write_input_tokens),
        number(usage.reasoning_output_tokens),
        text(message.turn_trigger.clone()),
        text(message.submission_evidence.clone()),
        message
            .claude_prompt_shape
            .map_or(Value::Null, |value| Value::Integer(i64::from(value))),
        text(
            message
                .claude_native_metadata
                .as_ref()
                .map(|value| serde_json::Value::Object(value.clone()).to_string()),
        ),
        match producer {
            SubmissionProducer::Wire => Value::Null,
            SubmissionProducer::LocalParser => Value::Text("local_parser".to_owned()),
        },
    ]
}

/// A stored row of one session: its per-session key and its columns.
type SessionRow = (i64, Vec<Value>);

/// One table's rows of one session, keyed by a per-session index.
struct SessionRows<'a> {
    table: &'a str,
    session_column: &'a str,
    key: &'a str,
    columns: &'a [&'a str],
    /// The column a search trigger watches (`after update of ...`).
    indexed: Option<usize>,
    /// Stamps written with `now`: on insert, and on update.
    inserted_stamps: &'a [&'a str],
    updated_stamps: &'a [&'a str],
}

/// A row [`sync_session_rows`] deleted, updated or added: its old and new
/// columns.
struct RowChange {
    old: Option<Vec<Value>>,
    new: Option<Vec<Value>>,
}

/// Brings one session's stored rows in line with `rows` (key, values). A
/// row whose columns are unchanged is left alone, and one whose indexed text
/// is unchanged keeps its search entry: rewriting every row of a session
/// that grew by one line rewrote and reindexed its whole history. Returns
/// the changes, or `None`, having written nothing, when a key repeats and
/// rows cannot be matched.
#[derive(Clone, Copy)]
enum KeyScope<'a> {
    All,
    From { from: i64, also: &'a [i64] },
}
impl KeyScope<'_> {
    fn select(&self, table: &str, session: &str, key: &str, columns: &str) -> String {
        let select = format!("select {key}, {columns} from {table} where {session} = ?");
        match self {
            Self::All => select,
            Self::From { also: [], .. } => format!("{select} and {key} >= ?"),
            Self::From { .. } => format!(
                "{select} and {key} >= ? union all {select} and {key} < ? and {key} in (select value from json_each(?))"
            ),
        }
    }
    fn parameters(&self, id: &str) -> Vec<Value> {
        let mut values = vec![Value::Text(id.to_owned())];
        if let Self::From { from, also } = self {
            values.push(Value::Integer(*from));
            if !also.is_empty() {
                values.extend([
                    Value::Text(id.to_owned()),
                    Value::Integer(*from),
                    Value::Text(serde_json::to_string(also).expect("integer array")),
                ]);
            }
        }
        values
    }
}

fn sync_session_rows(
    conn: &Connection,
    shape: &SessionRows<'_>,
    session_id: &str,
    now: &str,
    rows: &[(i64, Vec<Value>)],
) -> StoreResult<Option<Vec<RowChange>>> {
    sync_session_rows_in(conn, shape, session_id, now, rows, KeyScope::All)
}

fn sync_session_rows_in(
    conn: &Connection,
    shape: &SessionRows<'_>,
    session_id: &str,
    now: &str,
    rows: &[(i64, Vec<Value>)],
    scope: KeyScope<'_>,
) -> StoreResult<Option<Vec<RowChange>>> {
    let mut stored: HashMap<i64, Vec<Value>> = HashMap::new();
    {
        let mut select = conn.prepare_cached(&scope.select(
            shape.table,
            shape.session_column,
            shape.key,
            &shape.columns.join(", "),
        ))?;
        let mut cursor = select.query(params_from_iter(scope.parameters(session_id)))?;
        while let Some(row) = cursor.next()? {
            let values = (0..shape.columns.len())
                .map(|column| row.get::<_, Value>(column + 1))
                .collect::<Result<Vec<_>, _>>()?;
            if stored.insert(row.get(0)?, values).is_some() {
                return Ok(None);
            }
        }
    }
    let mut keys = HashSet::new();
    if !rows.iter().all(|(key, _)| keys.insert(*key)) {
        return Ok(None);
    }
    let mut updated = Vec::new();
    let mut added = Vec::new();
    for (key, values) in rows {
        match stored.remove(key) {
            Some(old) if old == *values => {}
            Some(old) => updated.push((*key, old, values)),
            None => added.push((*key, values)),
        }
    }
    let mut changes = Vec::new();
    // Rows the snapshot no longer has go first, so their keys are free
    // before any row is added.
    let mut delete = conn.prepare_cached(&format!(
        "delete from {} where {} = ? and {} = ?",
        shape.table, shape.session_column, shape.key
    ))?;
    for (key, old) in stored {
        delete.execute(params![session_id, key])?;
        changes.push(RowChange {
            old: Some(old),
            new: None,
        });
    }
    // A search trigger fires on any update that names its column, so an
    // unchanged text is left out of the update. Preserve the full writer's
    // delete/insert behavior. Scoped updates must retain rows referenced by
    // historical tools outside the delta: deleting a message cascades those
    // tools. Migration 027's ordered FTS trigger supports updates in place.
    for (key, old, values) in updated {
        if matches!(scope, KeyScope::All)
            && let Some(indexed) = shape.indexed
            && old[indexed] != values[indexed]
        {
            let row_id: i64 = conn
                .prepare_cached(&format!(
                    "select rowid from {} where {} = ? and {} = ?",
                    shape.table, shape.session_column, shape.key
                ))?
                .query_row(params![session_id, key], |row| row.get(0))?;
            delete.execute(params![session_id, key])?;
            let mut parameters = vec![
                Value::Integer(row_id),
                Value::Text(session_id.to_owned()),
                Value::Integer(key),
            ];
            parameters.extend(values.iter().cloned());
            parameters.extend(
                shape
                    .inserted_stamps
                    .iter()
                    .map(|_| Value::Text(now.to_owned())),
            );
            conn.prepare_cached(&format!(
                "insert into {} (rowid, {}, {}, {}{}) values (?, ?, ?, {}{})",
                shape.table,
                shape.session_column,
                shape.key,
                shape.columns.join(", "),
                shape
                    .inserted_stamps
                    .iter()
                    .map(|stamp| format!(", {stamp}"))
                    .collect::<String>(),
                vec!["?"; shape.columns.len()].join(", "),
                ", ?".repeat(shape.inserted_stamps.len()),
            ))?
            .execute(params_from_iter(parameters))?;
            changes.push(RowChange {
                old: Some(old),
                new: Some(values.clone()),
            });
            continue;
        }
        let columns: Vec<usize> = (0..shape.columns.len())
            .filter(|column| Some(*column) != shape.indexed || old[*column] != values[*column])
            .collect();
        let assignments: Vec<String> = columns
            .iter()
            .map(|column| format!("{} = ?", shape.columns[*column]))
            .chain(
                shape
                    .updated_stamps
                    .iter()
                    .map(|stamp| format!("{stamp} = ?")),
            )
            .collect();
        let mut parameters: Vec<Value> = columns
            .iter()
            .map(|column| values[*column].clone())
            .collect();
        parameters.extend(
            shape
                .updated_stamps
                .iter()
                .map(|_| Value::Text(now.to_owned())),
        );
        parameters.push(Value::Text(session_id.to_owned()));
        parameters.push(Value::Integer(key));
        conn.prepare_cached(&format!(
            "update {} set {} where {} = ? and {} = ?",
            shape.table,
            assignments.join(", "),
            shape.session_column,
            shape.key
        ))?
        .execute(params_from_iter(parameters))?;
        changes.push(RowChange {
            old: Some(old),
            new: Some(values.clone()),
        });
    }
    let mut insert = conn.prepare_cached(&format!(
        "insert into {} ({}, {}, {}{}) values (?, ?, {}{})",
        shape.table,
        shape.session_column,
        shape.key,
        shape.columns.join(", "),
        shape
            .inserted_stamps
            .iter()
            .map(|stamp| format!(", {stamp}"))
            .collect::<String>(),
        vec!["?"; shape.columns.len()].join(", "),
        ", ?".repeat(shape.inserted_stamps.len()),
    ))?;
    for (key, values) in added {
        let mut parameters = vec![Value::Text(session_id.to_owned()), Value::Integer(key)];
        parameters.extend(values.iter().cloned());
        parameters.extend(
            shape
                .inserted_stamps
                .iter()
                .map(|_| Value::Text(now.to_owned())),
        );
        insert.execute(params_from_iter(parameters))?;
        changes.push(RowChange {
            old: None,
            new: Some(values.clone()),
        });
    }
    Ok(Some(changes))
}

/// The rows one parse writes to a session's child tables, and their
/// digest. The digest is kept in `sessions.content_hash`: the collector is
/// the only writer of these rows, so while the digest matches, the stored
/// rows equal this parse's rows and need not be read back and compared.
/// On a forced reparse nearly every file is unchanged.
struct SessionContent {
    messages: Vec<(i64, Vec<Value>)>,
    /// Tool call columns with the message index where the message id goes;
    /// [`replace_tool_calls`] fills the id in from the stored messages.
    tool_calls: Vec<(i64, Vec<Value>)>,
    usage_events: Vec<(i64, Vec<Value>)>,
    usage_inputs: Vec<(i64, Vec<Value>)>,
    digest: String,
}

fn snapshot_resolver(snapshot: &SessionSnapshot) -> ProjectResolver {
    ProjectResolver::new(
        snapshot
            .project_hints
            .iter()
            .map(|hint| (hint.working_directory.clone(), hint.project_name.clone())),
    )
}

impl PreparedContent {
    fn apply(
        self,
        conn: &Connection,
        snapshot: &SessionSnapshot,
        now: &str,
        stored: Option<&str>,
        merges: bool,
        producer: SubmissionProducer,
    ) -> StoreResult<SessionContent> {
        let ids = resolve_usage_steps(conn, &self.resolution, now)?;
        if ids == self.planned_ids && !merges {
            if let Some(rows) = self.rows {
                return Ok(rows);
            }
            if stored == Some(self.digest.as_str()) {
                return Ok(SessionContent {
                    digest: self.digest,
                    ..SessionContent::snapshot_empty()
                });
            }
        }
        PREPARED_FALLBACKS.with(|value| value.set(value.get() + 1));
        super::write_budget::record_prepared_fallback();
        // Resolution already ran: rebuilding must not repeat its writes.
        let mut rows = SessionContent::snapshot_rows(snapshot, producer);
        (rows.usage_events, rows.usage_inputs) = usage_rows_from(snapshot, &self.resolution, &ids);
        rows.finish_digest();
        Ok(rows)
    }
}

impl SessionContent {
    fn snapshot_empty() -> Self {
        Self {
            messages: Vec::new(),
            tool_calls: Vec::new(),
            usage_events: Vec::new(),
            usage_inputs: Vec::new(),
            digest: String::new(),
        }
    }
    fn snapshot_rows(snapshot: &SessionSnapshot, producer: SubmissionProducer) -> Self {
        Self {
            messages: snapshot
                .messages
                .iter()
                .map(|message| (message.index, message_values(message, producer)))
                .collect(),
            tool_calls: snapshot
                .tool_calls
                .iter()
                .map(|tool| (tool.tool_index, tool_call_values(tool)))
                .collect(),
            ..Self::snapshot_empty()
        }
    }
    fn finish_digest(&mut self) {
        self.digest = content_digest(&[
            ("messages", &self.messages),
            ("tool_calls", &self.tool_calls),
            ("usage_events", &self.usage_events),
            ("usage_event_inputs", &self.usage_inputs),
        ]);
    }
    fn build(
        conn: &Connection,
        snapshot: &SessionSnapshot,
        now: &str,
        resolver: &ProjectResolver,
        source_type: SourceType,
        producer: SubmissionProducer,
    ) -> StoreResult<Self> {
        let mut rows = Self::snapshot_rows(snapshot, producer);
        let resolution = usage_resolution_steps(snapshot, resolver, source_type);
        let ids = resolve_usage_steps(conn, &resolution, now)?;
        (rows.usage_events, rows.usage_inputs) = usage_rows_from(snapshot, &resolution, &ids);
        rows.finish_digest();
        Ok(rows)
    }
}

/// SHA-256 over the tables' rows: each key and each column with its type.
fn content_digest(tables: &[(&str, &[SessionRow])]) -> String {
    let mut hasher = Sha256::new();
    digest_tables(&mut hasher, tables);
    digest_hex(hasher)
}

fn digest_tables(hasher: &mut Sha256, tables: &[(&str, &[SessionRow])]) {
    for (table, rows) in tables {
        // Preserve the schema-34 byte encoding for provenance-free messages.
        // A separate domain covers the complete row when any provenance exists.
        const PROVENANCE_START: usize = MESSAGE_COLUMNS.len() - 5;
        let messages = *table == "messages";
        let legacy_messages = messages
            && rows.iter().all(|(_, columns)| {
                columns[PROVENANCE_START..]
                    .iter()
                    .all(|value| *value == Value::Null)
            });
        hasher.update(table.as_bytes());
        if messages && !legacy_messages {
            hasher.update(b".submission_provenance");
        }
        hasher.update((rows.len() as u64).to_le_bytes());
        for (key, values) in rows.iter() {
            hasher.update(key.to_le_bytes());
            let values = if legacy_messages {
                &values[..PROVENANCE_START]
            } else {
                values.as_slice()
            };
            for value in values {
                match value {
                    Value::Null => hasher.update([0u8]),
                    Value::Integer(number) => {
                        hasher.update([1u8]);
                        hasher.update(number.to_le_bytes());
                    }
                    Value::Real(number) => {
                        hasher.update([2u8]);
                        hasher.update(number.to_bits().to_le_bytes());
                    }
                    Value::Text(text) => {
                        hasher.update([3u8]);
                        hasher.update((text.len() as u64).to_le_bytes());
                        hasher.update(text.as_bytes());
                    }
                    Value::Blob(bytes) => {
                        hasher.update([4u8]);
                        hasher.update((bytes.len() as u64).to_le_bytes());
                        hasher.update(bytes);
                    }
                }
            }
        }
    }
}

fn digest_hex(hasher: Sha256) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize().iter() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn replace_messages(
    conn: &Connection,
    id: &str,
    rows: &[(i64, Vec<Value>)],
    now: &str,
) -> StoreResult<()> {
    let shape = SessionRows {
        table: "messages",
        session_column: "session_id",
        key: "message_index",
        columns: &MESSAGE_COLUMNS,
        indexed: Some(CONTENT_PLAIN),
        inserted_stamps: &["created_at_db_utc", "updated_at_db_utc"],
        updated_stamps: &["updated_at_db_utc"],
    };
    if sync_session_rows(conn, &shape, id, now, rows)?.is_none() {
        // Unreachable while `(session_id, message_index)` is unique.
        return Err(StoreError::Refused(
            "a session has two messages with the same index".to_owned(),
        ));
    }
    Ok(())
}

fn replace_source_extras(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    now: &str,
) -> StoreResult<()> {
    match &snapshot.extra {
        Some(extra) if !extra.is_null() => {
            conn.prepare_cached(
                "insert into session_source_extras (session_row_id, extra_json, updated_at_utc)
                 values (?, ?, ?)
                 on conflict(session_row_id) do update set
                   extra_json = excluded.extra_json, updated_at_utc = excluded.updated_at_utc",
            )?
            .execute(params![id, extra.to_string(), now])?;
        }
        _ => {
            conn.prepare_cached("delete from session_source_extras where session_row_id = ?")?
                .execute([id])?;
        }
    }
    Ok(())
}

/// Stores the calls after `replace_messages`. `message_id` links the last
/// message stored before the call's `message_index` (the message that issued
/// it); it is null when the record has no index or no message precedes it.
/// The stored tool call columns a snapshot sets, in this order.
const TOOL_CALL_COLUMNS: [&str; 9] = [
    "message_id",
    "tool_name",
    "status",
    "started_at_utc",
    "finished_at_utc",
    "input_preview",
    "output_preview",
    "output_truncated",
    "error_message",
];
const OUTPUT_PREVIEW: usize = 6;

/// [`TOOL_CALL_COLUMNS`] values, with the message index standing in for the
/// message id.
fn tool_call_values(tool: &ToolCallRecord) -> Vec<Value> {
    let text =
        |value: Option<&str>| value.map_or(Value::Null, |value| Value::Text(value.to_owned()));
    vec![
        tool.message_index.map_or(Value::Null, Value::Integer),
        Value::Text(tool.tool_name.clone()),
        Value::Text(tool.status.clone()),
        text(iso_or_null(tool.started_at_utc.as_deref()).as_deref()),
        text(iso_or_null(tool.finished_at_utc.as_deref()).as_deref()),
        Value::Text(tool.input_preview.clone()),
        Value::Text(tool.output_preview.clone()),
        Value::Integer(i64::from(tool.output_truncated)),
        text(tool.error_message.as_deref()),
    ]
}

fn replace_tool_calls(
    conn: &Connection,
    id: &str,
    snapshot: &SessionSnapshot,
    mut rows: Vec<(i64, Vec<Value>)>,
) -> StoreResult<()> {
    // Each call links to the last stored message before its index; the
    // messages are already in place.
    let messages: Vec<(i64, i64)> = conn
        .prepare_cached(
            "select message_index, id from messages where session_id = ? order by message_index",
        )?
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (tool, (_, values)) in snapshot.tool_calls.iter().zip(rows.iter_mut()) {
        // Without an index the old `message_index < null` matched nothing.
        values[0] = tool
            .message_index
            .and_then(|limit| {
                messages
                    .partition_point(|(index, _)| *index < limit)
                    .checked_sub(1)
            })
            .map_or(Value::Null, |position| Value::Integer(messages[position].1));
    }
    let shape = SessionRows {
        table: "tool_calls",
        session_column: "session_id",
        key: "tool_index",
        columns: &TOOL_CALL_COLUMNS,
        indexed: Some(OUTPUT_PREVIEW),
        inserted_stamps: &[],
        updated_stamps: &[],
    };
    if sync_session_rows(conn, &shape, id, "", &rows)?.is_some() {
        return Ok(());
    }
    // Repeated tool indexes cannot be matched row by row: replace them all.
    conn.prepare_cached("delete from tool_calls where session_id = ?")?
        .execute([id])?;
    let mut insert = conn.prepare_cached(&format!(
        "insert into tool_calls (session_id, tool_index, {}) values (?, ?, {})",
        TOOL_CALL_COLUMNS.join(", "),
        vec!["?"; TOOL_CALL_COLUMNS.len()].join(", ")
    ))?;
    for (key, values) in rows {
        let mut parameters = vec![Value::Text(id.to_owned()), Value::Integer(key)];
        parameters.extend(values);
        insert.execute(params_from_iter(parameters))?;
    }
    Ok(())
}

fn usage_bucket(record: &UsageRecord) -> [i64; 6] {
    let usage = Usage::from(*record);
    [
        usage.input_tokens.unwrap_or(0),
        usage.cached_input_tokens.unwrap_or(0),
        usage.cache_write_input_tokens.unwrap_or(0),
        usage.output_tokens.unwrap_or(0),
        usage.reasoning_output_tokens.unwrap_or(0),
        usage.total_tokens().unwrap_or(0),
    ]
}

/// `_replaceUsageEvents` for a context-based (schema 16+) database.
/// The stored usage event columns a snapshot sets, in this order.
const USAGE_EVENT_COLUMNS: [&str; 15] = [
    "rollout_ordinal",
    "turn_ordinal",
    "epoch",
    "occurred_at_utc",
    "model",
    "path_context_id",
    "input_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "output_tokens",
    "reasoning_output_tokens",
    "total_tokens",
    "branch_scope",
    "derivation",
    "event_fingerprint",
];
const OCCURRED_AT: usize = 3;
const MODEL: usize = 4;

const USAGE_INPUT_COLUMNS: [&str; 4] = [
    "provider",
    "request_input_tokens",
    "model_context_window",
    "billable_units_json",
];

/// Daily partitions (`day_utc`, `model_key`) whose usage events changed;
/// `None` when a changed event's day cannot be read the way SQLite's
/// `strftime('%Y-%m-%d', ...)` would, so every partition is rebuilt.
type ChangedPartitions = Option<Vec<DailyPartition>>;

/// A daily usage partition: `day_utc` and `model_key`.
type DailyPartition = (String, String);

/// The session a batch just wrote, and the partitions whose events changed
/// when they are known.
#[derive(Clone, Copy)]
struct WrittenSession<'a> {
    id: &'a str,
    partitions: Option<&'a [DailyPartition]>,
}

/// `strftime('%Y-%m-%d', value)` for the stored ISO-8601 UTC times. `Err`
/// for any other shape.
fn usage_day(value: &Value) -> Result<Option<String>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::Text(text) => {
            let bytes = text.as_bytes();
            let shaped = bytes.len() > 10
                && bytes[..4].iter().all(u8::is_ascii_digit)
                && bytes[4] == b'-'
                && bytes[5..7].iter().all(u8::is_ascii_digit)
                && bytes[7] == b'-'
                && bytes[8..10].iter().all(u8::is_ascii_digit)
                && bytes[10] == b'T'
                && text.ends_with('Z');
            if shaped {
                Ok(Some(text[..10].to_owned()))
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

#[derive(Default)]
struct UsageResolution {
    steps: Vec<UsageStep>,
    event_contexts: Vec<usize>,
}
enum UsageStep {
    Project(String),
    Context {
        directory: Option<String>,
        unc: Option<String>,
        project: Option<String>,
    },
}

fn usage_resolution_steps(
    snapshot: &SessionSnapshot,
    resolver: &ProjectResolver,
    source_type: SourceType,
) -> UsageResolution {
    let mut projects = HashSet::new();
    let mut contexts = HashMap::new();
    let mut resolution = UsageResolution::default();
    for event in &snapshot.usage_events {
        let project = resolver.resolve(event.working_directory.as_deref(), source_type);
        if let Some(name) = &project
            && projects.insert(name.clone())
        {
            resolution.steps.push(UsageStep::Project(name.clone()));
        }
        let key = (
            event.working_directory.clone(),
            event.working_directory_unc.clone(),
        );
        let next = contexts.len();
        let slot = *contexts.entry(key).or_insert_with(|| {
            resolution.steps.push(UsageStep::Context {
                directory: event.working_directory.clone(),
                unc: event.working_directory_unc.clone(),
                project,
            });
            next
        });
        resolution.event_contexts.push(slot);
    }
    resolution
}

fn planned_usage_ids(
    conn: &Connection,
    resolution: &UsageResolution,
) -> StoreResult<Option<Vec<i64>>> {
    let mut ids = Vec::new();
    for step in &resolution.steps {
        match step {
            UsageStep::Project(name) => {
                if lookup_project_id(conn, name)?.is_none() {
                    return Ok(None);
                }
            }
            UsageStep::Context { directory, unc, .. } => {
                let Some(id) = lookup_usage_path_context(
                    conn,
                    directory.as_deref(),
                    directory.as_deref(),
                    unc.as_deref(),
                )?
                else {
                    return Ok(None);
                };
                ids.push(id);
            }
        }
    }
    Ok(Some(ids))
}

fn resolve_usage_steps(
    conn: &Connection,
    resolution: &UsageResolution,
    now: &str,
) -> StoreResult<Vec<i64>> {
    let mut projects = HashMap::new();
    let mut ids = Vec::new();
    for step in &resolution.steps {
        match step {
            UsageStep::Project(name) => {
                projects.insert(name, upsert_auto_project(conn, name, now)?);
            }
            UsageStep::Context {
                directory,
                unc,
                project,
            } => {
                let project_id = project
                    .as_ref()
                    .and_then(|name| projects.get(name))
                    .copied();
                ids.push(resolve_usage_path_context(
                    conn,
                    directory.as_deref(),
                    directory.as_deref(),
                    unc.as_deref(),
                    project_id,
                )?);
            }
        }
    }
    Ok(ids)
}

/// Pure row building from authoritative (or read-only planned) context ids.
fn usage_rows_from(
    snapshot: &SessionSnapshot,
    resolution: &UsageResolution,
    ids: &[i64],
) -> (Vec<SessionRow>, Vec<SessionRow>) {
    let text =
        |value: Option<&str>| value.map_or(Value::Null, |value| Value::Text(value.to_owned()));
    let number = |value: Option<i64>| value.map_or(Value::Null, Value::Integer);
    let mut events = Vec::with_capacity(snapshot.usage_events.len());
    let mut inputs = Vec::new();
    for (event, slot) in snapshot.usage_events.iter().zip(&resolution.event_contexts) {
        let context_id = ids[*slot];
        let buckets = usage_bucket(&event.usage);
        let mut values = vec![
            number(event.rollout_ordinal),
            number(event.turn_ordinal),
            Value::Integer(event.counter_epoch),
            text(iso_or_null(event.occurred_at_utc.as_deref()).as_deref()),
            text(event.model.as_deref()),
            Value::Integer(context_id),
        ];
        values.extend(buckets.iter().map(|bucket| Value::Integer(*bucket)));
        values.push(Value::Text(event.branch_scope.clone()));
        values.push(Value::Text(event.derivation.clone()));
        values.push(Value::Text(event.event_fingerprint.clone()));
        events.push((event.source_record_ordinal, values));
        let units = event
            .billable_units
            .as_ref()
            .map(|units| serde_json::Value::Object(units.clone()).to_string());
        if event.provider.is_some()
            || event.request_input_tokens.is_some()
            || event.model_context_window.is_some()
            || units.is_some()
        {
            inputs.push((
                event.source_record_ordinal,
                vec![
                    text(event.provider.as_deref()),
                    number(event.request_input_tokens),
                    number(event.model_context_window),
                    text(units.as_deref()),
                ],
            ));
        }
    }
    (events, inputs)
}

fn sync_usage_events(
    conn: &Connection,
    id: &str,
    now: &str,
    events: &[(i64, Vec<Value>)],
    inputs: &[(i64, Vec<Value>)],
) -> StoreResult<ChangedPartitions> {
    sync_usage_events_in(conn, id, now, events, inputs, KeyScope::All)
}

fn sync_usage_events_in(
    conn: &Connection,
    id: &str,
    now: &str,
    events: &[(i64, Vec<Value>)],
    inputs: &[(i64, Vec<Value>)],
    scope: KeyScope<'_>,
) -> StoreResult<ChangedPartitions> {
    let event_shape = SessionRows {
        table: "usage_events",
        session_column: "session_row_id",
        key: "source_record_ordinal",
        columns: &USAGE_EVENT_COLUMNS,
        indexed: None,
        inserted_stamps: &[],
        updated_stamps: &[],
    };
    let input_shape = SessionRows {
        table: "usage_event_inputs",
        session_column: "session_row_id",
        key: "source_record_ordinal",
        columns: &USAGE_INPUT_COLUMNS,
        indexed: None,
        inserted_stamps: &[],
        updated_stamps: &[],
    };
    // Both tables are keyed by (session, ordinal), so keys never repeat.
    let changes =
        sync_session_rows_in(conn, &event_shape, id, now, events, scope)?.unwrap_or_default();
    sync_session_rows_in(conn, &input_shape, id, now, inputs, scope)?;
    let mut partitions: Vec<DailyPartition> = Vec::new();
    for values in changes
        .iter()
        .flat_map(|change| change.old.iter().chain(change.new.iter()))
    {
        let Ok(day) = usage_day(&values[OCCURRED_AT]) else {
            return Ok(None);
        };
        let Some(day) = day else { continue };
        let model = match &values[MODEL] {
            Value::Text(model) => model.clone(),
            _ => String::new(),
        };
        if !partitions.contains(&(day.clone(), model.clone())) {
            partitions.push((day, model));
        }
    }
    Ok(Some(partitions))
}

// ---------------------------------------------------------------------------
// Identity merge

struct MetadataSnapshot {
    row_id: i64,
    id: String,
    is_pinned: bool,
    project_override: bool,
    project_id: Option<i64>,
    project_name: Option<String>,
    updated_at_value: Option<String>,
    is_archived: bool,
    archived_at_value: Option<String>,
    archive_reason: Option<String>,
    eval_ready: bool,
    eval_status: Option<String>,
    eval_notes: Option<String>,
    eval_expected_output: Option<String>,
    eval_reviewed_at_value: Option<String>,
    eval_updated_at_value: Option<String>,
}

impl MetadataSnapshot {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let flag = |name: &str| -> rusqlite::Result<bool> {
            Ok(row.get::<_, Option<i64>>(name)?.unwrap_or(0) == 1)
        };
        Ok(Self {
            row_id: row.get("session_rowid")?,
            id: row.get("id")?,
            is_pinned: flag("is_pinned")?,
            project_override: flag("project_override")?,
            project_id: row.get("project_id")?,
            project_name: row.get("project_name_snapshot")?,
            updated_at_value: row.get("updated_at_utc")?,
            is_archived: flag("is_archived")?,
            archived_at_value: row.get("archived_at_utc")?,
            archive_reason: row.get("archive_reason")?,
            eval_ready: flag("eval_ready")?,
            eval_status: row.get("eval_status")?,
            eval_notes: row.get("eval_notes")?,
            eval_expected_output: row.get("eval_expected_output")?,
            eval_reviewed_at_value: row.get("eval_reviewed_at_utc")?,
            eval_updated_at_value: row.get("eval_updated_at_utc")?,
        })
    }
}

struct IdentityMerge {
    alternate_ids: Vec<String>,
    alternate_row_ids: Vec<i64>,
    is_pinned: bool,
    project: usize,
    archive: usize,
    evaluation: usize,
    snapshots: Vec<MetadataSnapshot>,
    tag_created_at_by_id: BTreeMap<i64, String>,
    path_aliases: Vec<String>,
}

fn identity_preference(id: &str) -> i32 {
    if id.starts_with("source:") {
        2
    } else if id.starts_with("source-status:") {
        1
    } else {
        0
    }
}

fn compare_metadata_tie_break(left: &MetadataSnapshot, right: &MetadataSnapshot) -> Ordering {
    identity_preference(&left.id)
        .cmp(&identity_preference(&right.id))
        .then_with(|| compare_utf16(&right.id, &left.id))
        .then_with(|| right.row_id.cmp(&left.row_id))
}

fn latest_metadata(
    snapshots: &[MetadataSnapshot],
    canonical: Option<usize>,
    timestamp: impl Fn(&MetadataSnapshot) -> Option<DartDateTime>,
) -> usize {
    let mut winner = canonical.unwrap_or(0);
    for (index, snapshot) in snapshots.iter().enumerate() {
        if index == winner {
            continue;
        }
        let compared = compare_nullable(timestamp(snapshot), timestamp(&snapshots[winner]));
        if compared == Ordering::Greater
            || (canonical.is_none()
                && compared == Ordering::Equal
                && compare_metadata_tie_break(snapshot, &snapshots[winner]) == Ordering::Greater)
        {
            winner = index;
        }
    }
    winner
}

/// `_captureIdentityMergeState`.
/// How [`capture_identity_merge`] finds a session's other rows.
#[derive(Clone, Copy)]
enum IdentityLookup<'a> {
    /// Every stored session ID is trimmed, so an exact match through the
    /// `(harness, session_id)` index finds the same rows as `trim(...)`.
    Indexed,
    /// Some stored ID has surrounding spaces: compare every row.
    Scan,
    Planned(&'a [String]),
}

impl IdentityLookup<'_> {
    fn for_batch(conn: &Connection) -> StoreResult<Self> {
        let untrimmed: bool = conn
            .prepare_cached(
                "select exists(select 1 from sessions
                 where session_id <> trim(session_id) or session_id = ''
                   or (session_id is not null and trim(session_id) = ''))",
            )?
            .query_row([], |row| row.get(0))?;
        Ok(if untrimmed { Self::Scan } else { Self::Indexed })
    }
}

fn capture_identity_merge(
    conn: &Connection,
    canonical_id: &str,
    snapshot: &SessionSnapshot,
    lookup: IdentityLookup<'_>,
) -> StoreResult<Option<IdentityMerge>> {
    let stable = snapshot
        .session
        .session_id
        .as_deref()
        .map(trim)
        .unwrap_or("");
    if stable.is_empty() {
        return Ok(None);
    }
    // Logical lookup/search policy does not establish physical-file equivalence
    // for a NULL-ID fallback. Folded search keys are not alias evidence.
    let case_sensitive = physical_paths_are_case_sensitive(source_type(snapshot));
    let source = &snapshot.source;
    let mut raw_keys: Vec<&str> = vec![
        &source.path,
        &source.mapped_source_file_path,
        &source.display_path,
        &source.platform_path,
    ];
    if !case_sensitive {
        raw_keys.extend(source.normalized_path_keys.iter().map(String::as_str));
    }
    if let Some(unc) = &source.unc_path {
        raw_keys.push(unc);
    }
    let mut path_keys: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for key in raw_keys {
        if !seen.insert(key) {
            continue;
        }
        let normalized = normalize_identity_path(key, case_sensitive);
        if !normalized.is_empty() {
            path_keys.push(normalized);
        }
    }
    let placeholders = vec!["?"; path_keys.len()].join(", ");
    let column = |name: &str| {
        if case_sensitive {
            format!("replace(coalesce({name}, ''), '\\', '/')")
        } else {
            format!("replace(lower(coalesce({name}, '')), '\\', '/')")
        }
    };
    let id_suffix = |offset: usize| {
        if case_sensitive {
            format!("replace(substr(id, {offset}), '\\', '/')")
        } else {
            format!("replace(lower(substr(id, {offset})), '\\', '/')")
        }
    };
    let path_match = format!(
        "{} in ({placeholders})
                or {} in ({placeholders})
                or {} in ({placeholders})
                or {} in ({placeholders})
                or (id like 'source:%' and source_type = 'windows' and {} in ({placeholders}))
                or (id like 'source-status:%' and source_type = 'windows' and {} in ({placeholders}))",
        column("source_file_path"),
        column("source_file_unc_path"),
        column("display_path"),
        column("platform_path"),
        id_suffix(8),
        id_suffix(15),
    );
    // Both forms select the same rows. The scan form wraps `session_id` in
    // `trim(...)`, which no index covers, so it reads every session; with
    // trimmed IDs each branch uses the key, the `(harness, session_id)`
    // index, or the few rows without a session ID.
    let sql = match lookup {
        IdentityLookup::Planned(_) => "select rowid as session_rowid, * from sessions where id in (select value from json_each(?1))".to_owned(),
        IdentityLookup::Scan => format!(
            "select rowid as session_rowid, * from sessions
         where id = ?1
            or (id <> ?2 and harness = ?3 and (
              trim(coalesce(session_id, '')) = ?4
              or (trim(coalesce(session_id, '')) = '' and source_type = ?5 and (
                {path_match}
              ))
            ))"
        ),
        IdentityLookup::Indexed => format!(
            "select rowid as session_rowid, * from sessions where id = ?1
         union
         select rowid as session_rowid, * from sessions
         where harness = ?3 and session_id = ?4 and id <> ?2
         union
         select rowid as session_rowid, * from sessions
         where session_id is null and id <> ?2 and harness = ?3 and source_type = ?5 and (
                {path_match}
              )"
        ),
    };
    let mut values: Vec<rusqlite::types::Value> = vec![
        canonical_id.to_owned().into(),
        canonical_id.to_owned().into(),
        snapshot.harness.clone().into(),
        stable.to_owned().into(),
        source.environment.clone().into(),
    ];
    for _ in 0..6 {
        values.extend(path_keys.iter().cloned().map(rusqlite::types::Value::from));
    }
    if let IdentityLookup::Planned(ids) = lookup {
        values = vec![
            serde_json::to_string(ids)
                .expect("identity IDs serialize")
                .into(),
        ];
    }
    let mut statement = conn.prepare(&sql)?;
    let snapshots: Vec<MetadataSnapshot> = statement
        .query_map(params_from_iter(values), |row| {
            MetadataSnapshot::from_row(row)
        })?
        .collect::<Result<_, _>>()?;
    let alternates: Vec<&MetadataSnapshot> =
        snapshots.iter().filter(|s| s.id != canonical_id).collect();
    if alternates.is_empty() {
        return Ok(None);
    }
    let alternate_ids: Vec<String> = alternates.iter().map(|s| s.id.clone()).collect();
    let alternate_row_ids: Vec<i64> = alternates.iter().map(|s| s.row_id).collect();
    let canonical = snapshots.iter().position(|s| s.id == canonical_id);
    let project = latest_metadata(&snapshots, canonical, |s| {
        parse_time(s.updated_at_value.as_deref())
    });
    let archive = latest_metadata(&snapshots, canonical, |s| {
        parse_time(s.archived_at_value.as_deref())
    });
    let evaluation = latest_metadata(&snapshots, canonical, |s| {
        parse_time(s.eval_updated_at_value.as_deref())
    });
    let owner_ids: Vec<String> = snapshots.iter().map(|s| s.id.clone()).collect();
    let owner_placeholders = vec!["?"; owner_ids.len()].join(", ");
    let mut tag_created_at_by_id: BTreeMap<i64, String> = BTreeMap::new();
    let mut tag_statement = conn.prepare(&format!(
        "select tag_id, created_at_utc from session_tags where session_id in ({owner_placeholders})"
    ))?;
    let tags = tag_statement.query_map(params_from_iter(owner_ids.iter()), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for tag in tags {
        let (tag_id, created_at) = tag?;
        let keep = match tag_created_at_by_id.get(&tag_id) {
            Some(existing) => compare_utf16(&created_at, existing) == Ordering::Less,
            None => true,
        };
        if keep {
            tag_created_at_by_id.insert(tag_id, created_at);
        }
    }
    let mut alias_statement = conn.prepare(&format!(
        "select path_key from session_path_keys where session_id in ({owner_placeholders})"
    ))?;
    let mut path_aliases: Vec<String> = Vec::new();
    for alias in alias_statement.query_map(params_from_iter(owner_ids.iter()), |row| {
        row.get::<_, String>(0)
    })? {
        let alias = alias?;
        if !path_aliases.contains(&alias) {
            path_aliases.push(alias);
        }
    }
    let is_pinned = snapshots.iter().any(|s| s.is_pinned);
    Ok(Some(IdentityMerge {
        alternate_ids,
        alternate_row_ids,
        is_pinned,
        project,
        archive,
        evaluation,
        snapshots,
        tag_created_at_by_id,
        path_aliases,
    }))
}

/// `_applyIdentityMerge`.
fn apply_identity_merge(
    conn: &Connection,
    canonical_id: &str,
    merge: &IdentityMerge,
) -> StoreResult<()> {
    let project = &merge.snapshots[merge.project];
    let archive = &merge.snapshots[merge.archive];
    let evaluation = &merge.snapshots[merge.evaluation];
    conn.execute(
        "update sessions
         set is_pinned = ?, project_override = ?, project_id = ?, project_name_snapshot = ?,
             is_archived = ?, archived_at_utc = ?, archive_reason = ?, eval_ready = ?,
             eval_status = ?, eval_notes = ?, eval_expected_output = ?,
             eval_reviewed_at_utc = ?, eval_updated_at_utc = ?,
             updated_at_utc = case when julianday(?) > julianday(updated_at_utc) then ? else updated_at_utc end
         where id = ?",
        params![
            merge.is_pinned,
            project.project_override,
            project.project_id,
            project.project_name,
            archive.is_archived,
            archive.archived_at_value,
            archive.archive_reason,
            evaluation.eval_ready,
            evaluation.eval_status,
            evaluation.eval_notes,
            evaluation.eval_expected_output,
            evaluation.eval_reviewed_at_value,
            evaluation.eval_updated_at_value,
            project.updated_at_value,
            project.updated_at_value,
            canonical_id,
        ],
    )?;
    checkpoints::invalidate_for_session(conn, canonical_id)?;
    for alternate in &merge.alternate_ids {
        conn.execute(
            "delete from usage_events where session_row_id = ?",
            [alternate],
        )?;
        conn.execute(
            "delete from usage_event_inputs where session_row_id = ?",
            [alternate],
        )?;
        conn.execute("delete from tool_calls where session_id = ?", [alternate])?;
        conn.execute("delete from messages where session_id = ?", [alternate])?;
        conn.execute("delete from session_tags where session_id = ?", [alternate])?;
        conn.execute(
            "delete from session_path_keys where session_id = ?",
            [alternate],
        )?;
    }
    for row_id in &merge.alternate_row_ids {
        conn.execute("delete from session_search where rowid = ?", [row_id])?;
    }
    for alternate in &merge.alternate_ids {
        conn.execute("delete from sessions where id = ?", [alternate])?;
    }
    for (tag_id, created_at) in &merge.tag_created_at_by_id {
        conn.execute(
            "insert or ignore into session_tags (session_id, tag_id, created_at_utc) values (?, ?, ?)",
            params![canonical_id, tag_id, created_at],
        )?;
    }
    for alias in &merge.path_aliases {
        conn.execute(
            "insert or ignore into session_path_keys (session_id, path_key) values (?, ?)",
            params![canonical_id, alias],
        )?;
    }
    refresh_session_search_row(conn, canonical_id)?;
    // With immediate enforcement every statement above already failed on a
    // violation. The full check reads every table: about ten seconds per
    // merge on a large database, which held the write lock that long.
    let enforced = conn.query_row("pragma foreign_keys", [], |row| row.get::<_, i64>(0))? == 1
        && conn.query_row("pragma defer_foreign_keys", [], |row| row.get::<_, i64>(0))? == 0;
    if enforced {
        return Ok(());
    }
    let violations: i64 =
        conn.query_row("select count(*) from pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    if violations > 0 {
        return Err(super::schema::StoreError::Refused(
            "Session identity reconciliation left foreign-key violations.".to_owned(),
        ));
    }
    Ok(())
}

fn refresh_session_search_row(conn: &Connection, session_id: &str) -> StoreResult<()> {
    let row = conn
        .query_row(
            "select s.rowid,
               coalesce(s.title, ''), coalesce(s.summary, ''),
               coalesce((select group_concat(tc.tool_name, ' ') from tool_calls tc where tc.session_id = s.id), ''),
               coalesce(s.display_path, ''),
               coalesce((select group_concat(pk.path_key, ' ') from session_path_keys pk where pk.session_id = s.id), ''),
               coalesce(s.project_name_snapshot, p.name, ''),
               coalesce((select group_concat(t.name, ' ') from session_tags st join tags t on t.id = st.tag_id where st.session_id = s.id), '')
             from sessions s left join projects p on p.id = s.project_id
             where s.id = ?",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    [
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                    ],
                ))
            },
        )
        .optional()?;
    let Some((rowid, values)) = row else {
        return Ok(());
    };
    conn.execute("delete from session_search where rowid = ?", [rowid])?;
    conn.execute(
        "insert into session_search (rowid, title, summary, tool_names, display_path,
           normalized_path_keys, project_name, tags) values (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            rowid, values[0], values[1], values[2], values[3], values[4], values[5], values[6]
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Legacy fork/subagent usage reconciliation

struct LegacyUsageSession {
    row_id: String,
    parent_logical_id: String,
    parser_version: i64,
    projection_status: String,
    has_aggregate_usage: bool,
}

const LEGACY_COLUMNS: &str = "id, session_id, forked_from_id, parent_thread_id, parser_version,
    usage_projection_status, input_tokens, output_tokens, cached_input_tokens, total_tokens";

pub(super) const LEGACY_PREDICATE: &str = "history_base_thread_id is null
    and subagent_history_start_ordinal is null
    and ((forked_from_id is not null and forked_from_id <> '')
      or (parent_thread_id is not null and parent_thread_id <> ''))";

impl LegacyUsageSession {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let forked: Option<String> = row.get("forked_from_id")?;
        let parent: Option<String> = row.get("parent_thread_id")?;
        let forked = forked.as_deref().map(trim).unwrap_or("").to_owned();
        let parent = parent.as_deref().map(trim).unwrap_or("").to_owned();
        let positive = |name: &str| -> rusqlite::Result<bool> {
            Ok(row.get::<_, Option<i64>>(name)?.unwrap_or(0) > 0)
        };
        Ok(Self {
            row_id: row.get("id")?,
            parent_logical_id: if forked.is_empty() { parent } else { forked },
            parser_version: row.get("parser_version")?,
            projection_status: row.get("usage_projection_status")?,
            has_aggregate_usage: positive("input_tokens")?
                || positive("output_tokens")?
                || positive("cached_input_tokens")?
                || positive("total_tokens")?,
        })
    }
}

fn set_projection_status(conn: &Connection, row_id: &str, status: &str) -> StoreResult<()> {
    conn.prepare_cached("update sessions set usage_projection_status = ? where id = ?")?
        .execute(params![status, row_id])?;
    Ok(())
}

/// Returns how many events changed scope.
fn mark_unresolved(conn: &Connection, row_id: &str, status: &str) -> StoreResult<usize> {
    let changed = conn
        .prepare_cached(
            "update usage_events set branch_scope = 'ambiguous'
             where session_row_id = ? and branch_scope <> 'ambiguous'",
        )?
        .execute([row_id])?;
    set_projection_status(conn, row_id, status)?;
    Ok(changed)
}

/// `_reconcileAffectedLegacyUsage`. Returns the session IDs whose daily
/// projections must be rebuilt (the replaced session, then the children
/// whose event scopes changed) and whether the replaced session's own
/// scopes changed.
fn reconcile_affected_legacy_usage(
    conn: &Connection,
    harness: &str,
    replaced_row_id: &str,
    replaced_logical_id: Option<&str>,
) -> StoreResult<(Vec<String>, bool, Vec<String>)> {
    let mut affected: Vec<LegacyUsageSession> = Vec::new();
    let mut affected_index: HashMap<String, usize> = HashMap::new();
    let mut add =
        |session: LegacyUsageSession, affected: &mut Vec<LegacyUsageSession>| match affected_index
            .get(&session.row_id)
        {
            Some(index) => affected[*index] = session,
            None => {
                affected_index.insert(session.row_id.clone(), affected.len());
                affected.push(session);
            }
        };
    {
        let mut statement = conn.prepare_cached(&format!(
            "select {LEGACY_COLUMNS} from sessions where id = ? and {LEGACY_PREDICATE}"
        ))?;
        let rows = statement.query_map([replaced_row_id], LegacyUsageSession::from_row)?;
        for row in rows {
            add(row?, &mut affected);
        }
    }
    let logical = replaced_logical_id.map(trim).unwrap_or("");
    let mut pending: Vec<String> = if logical.is_empty() {
        Vec::new()
    } else {
        vec![logical.to_owned()]
    };
    let mut visited: HashSet<String> = HashSet::new();
    while let Some(parent_id) = pending.pop() {
        if !visited.insert(parent_id.clone()) {
            continue;
        }
        let mut statement = conn.prepare_cached(&format!(
            "select {LEGACY_COLUMNS}, ({LEGACY_PREDICATE}) as needs_reconciliation
             from sessions
             where harness = ? and (forked_from_id = ? or ((forked_from_id is null or forked_from_id = '') and parent_thread_id = ?))"
        ))?;
        let rows = statement.query_map(params![harness, parent_id, parent_id], |row| {
            let needs: i64 = row.get("needs_reconciliation")?;
            let session_id: Option<String> = row.get("session_id")?;
            Ok((needs == 1, session_id, LegacyUsageSession::from_row(row)?))
        })?;
        for row in rows {
            let (needs, session_id, session) = row?;
            if needs {
                add(session, &mut affected);
            }
            let descendant = session_id.as_deref().map(trim).unwrap_or("").to_owned();
            if !descendant.is_empty() && !visited.contains(&descendant) {
                pending.push(descendant);
            }
        }
    }

    let mut parent_cache: HashMap<String, Vec<LegacyUsageSession>> = HashMap::new();
    let parents_for = |conn: &Connection,
                       cache: &mut HashMap<String, Vec<LegacyUsageSession>>,
                       parent: &str|
     -> StoreResult<Vec<(String, i64, String, bool)>> {
        if !cache.contains_key(parent) {
            let mut statement = conn.prepare_cached(&format!(
                "select {LEGACY_COLUMNS} from sessions where session_id = ? and harness = ? order by id"
            ))?;
            let rows = statement
                .query_map([parent, harness], LegacyUsageSession::from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            cache.insert(parent.to_owned(), rows);
        }
        Ok(cache[parent]
            .iter()
            .map(|p| {
                (
                    p.row_id.clone(),
                    p.parser_version,
                    p.projection_status.clone(),
                    p.has_aggregate_usage,
                )
            })
            .collect())
    };
    let parent_logical_of = |conn: &Connection,
                             cache: &mut HashMap<String, Vec<LegacyUsageSession>>,
                             parent: &str|
     -> StoreResult<Option<(String, String)>> {
        let parents = parents_for(conn, cache, parent)?;
        if parents.len() != 1 {
            return Ok(None);
        }
        let row = &cache[parent][0];
        Ok(Some((parents[0].0.clone(), row.parent_logical_id.clone())))
    };

    let mut rescoped: HashSet<String> = HashSet::new();
    for child in &affected {
        if !is_current_parser(harness, child.parser_version) {
            if mark_unresolved(conn, &child.row_id, "legacy_pending")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        // hasCycle
        let mut cycle = false;
        {
            let mut seen: HashSet<String> = HashSet::from([child.row_id.clone()]);
            let mut current_parent = child.parent_logical_id.clone();
            while !current_parent.is_empty() {
                let Some((parent_row, grand_parent)) =
                    parent_logical_of(conn, &mut parent_cache, &current_parent)?
                else {
                    break;
                };
                if !seen.insert(parent_row) {
                    cycle = true;
                    break;
                }
                current_parent = grand_parent;
            }
        }
        if cycle {
            if mark_unresolved(conn, &child.row_id, "ambiguous")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        let child_has_usage: bool = conn
            .prepare_cached("select exists(select 1 from usage_events where session_row_id = ?)")?
            .query_row([&child.row_id], |row| row.get(0))?;
        if !child_has_usage {
            if !child.has_aggregate_usage {
                set_projection_status(conn, &child.row_id, "complete")?;
            } else {
                if mark_unresolved(conn, &child.row_id, "ambiguous")? > 0 {
                    rescoped.insert(child.row_id.clone());
                }
            }
            continue;
        }
        let parents = parents_for(conn, &mut parent_cache, &child.parent_logical_id)?;
        if parents.is_empty() {
            if mark_unresolved(conn, &child.row_id, "missing_parent")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        if parents.len() != 1 {
            if mark_unresolved(conn, &child.row_id, "ambiguous")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        let (parent_row, parent_version, parent_status, parent_aggregate) = parents[0].clone();
        if !is_current_parser(harness, parent_version) {
            if mark_unresolved(conn, &child.row_id, "legacy_pending")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        let (parent_has_usage, prefix) = shared_usage_prefix(conn, &parent_row, &child.row_id)?;
        if !parent_has_usage && (parent_status != "complete" || parent_aggregate) {
            if mark_unresolved(conn, &child.row_id, "ambiguous")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        if parent_has_usage && prefix == 0 {
            if mark_unresolved(conn, &child.row_id, "ambiguous")? > 0 {
                rescoped.insert(child.row_id.clone());
            }
            continue;
        }
        // Only rows whose scope differs are written, so a child whose usage
        // is already scoped costs a read of its fingerprints, not a rewrite
        // of its events and a rebuild of its days.
        let changed = if prefix == 0 {
            conn.prepare_cached(
                "update usage_events set branch_scope = 'local'
                 where session_row_id = ? and branch_scope <> 'local'",
            )?
            .execute([&child.row_id])?
        } else {
            let inherited_end: i64 = conn
                .prepare_cached(
                    "select source_record_ordinal from usage_events where session_row_id = ?
                     order by source_record_ordinal limit 1 offset ?",
                )?
                .query_row(params![child.row_id, prefix as i64 - 1], |row| row.get(0))?;
            conn.prepare_cached(
                "update usage_events set branch_scope = case
                   when source_record_ordinal <= ?1 then 'inherited' else 'local' end
                 where session_row_id = ?2 and branch_scope is not (case
                   when source_record_ordinal <= ?1 then 'inherited' else 'local' end)",
            )?
            .execute(params![inherited_end, child.row_id])?
        };
        if changed > 0 {
            rescoped.insert(child.row_id.clone());
        }
        set_projection_status(conn, &child.row_id, "complete")?;
    }
    let mut result = vec![replaced_row_id.to_owned()];
    let mut changed = Vec::new();
    for session in affected {
        let current: String = conn.query_row(
            "select usage_projection_status from sessions where id=?",
            [&session.row_id],
            |row| row.get(0),
        )?;
        if rescoped.contains(&session.row_id) || current != session.projection_status {
            changed.push(session.row_id.clone());
        }
        if rescoped.contains(&session.row_id) && !result.contains(&session.row_id) {
            result.push(session.row_id);
        }
    }
    for id in &changed {
        checkpoints::invalidate_for_session(conn, id)?;
    }
    Ok((result, rescoped.contains(replaced_row_id), changed))
}

/// Whether session `parent_row` has usage events, and how many of its first
/// event fingerprints equal the first of `child_row`'s. Both histories are
/// read side by side only up to the first difference: a parent's history is
/// usually far longer than what a child shares with it.
fn shared_usage_prefix(
    conn: &Connection,
    parent_row: &str,
    child_row: &str,
) -> StoreResult<(bool, usize)> {
    let mut parent_statement = conn.prepare_cached(
        "select event_fingerprint from usage_events as parent_events
         where session_row_id = ? order by source_record_ordinal",
    )?;
    let mut child_statement = conn.prepare_cached(
        "select event_fingerprint from usage_events as child_events
         where session_row_id = ? order by source_record_ordinal",
    )?;
    let mut parent_events = parent_statement.query([parent_row])?;
    let mut child_events = child_statement.query([child_row])?;
    let mut parent_has_usage = false;
    let mut prefix = 0;
    while let Some(parent) = parent_events.next()? {
        parent_has_usage = true;
        let Some(child) = child_events.next()? else {
            break;
        };
        if parent.get_ref(0)? != child.get_ref(0)? {
            break;
        }
        prefix += 1;
    }
    Ok((parent_has_usage, prefix))
}

/// Whether `version` is this collector's parser version for `harness`.
/// Harnesses the viewer does not version are always current.
fn is_current_parser(harness: &str, version: i64) -> bool {
    parser_version_key(harness).is_none_or(|(_, current)| current == version)
}

/// `UsageSummaryRepository.replaceDailyProjectionsInCurrentTransaction` for
/// the active (schema 16+) generation. New rows start with unknown cost; the
/// viewer's pricing maintenance fills in prices from the dirty partitions.
/// Rebuilds the daily usage rows of `session_ids` and marks them for
/// repricing. For `written` (a session and the partitions whose events
/// changed, when known) only those partitions are rebuilt: the others keep
/// their priced rows instead of all waiting for repricing again.
fn replace_daily_projections(
    conn: &Connection,
    session_ids: &[String],
    written: Option<WrittenSession<'_>>,
) -> StoreResult<()> {
    let now = DartDateTime::now().to_iso8601();
    for id in session_ids {
        if let Some(WrittenSession {
            id: written_id,
            partitions: Some(partitions),
        }) = written
            && written_id == id
        {
            replace_daily_partitions(conn, id, partitions, &now)?;
            continue;
        }
        conn.prepare_cached("delete from usage_session_daily where session_id = ?")?
            .execute([id])?;
        conn.prepare_cached(
            "insert into usage_session_daily (
               session_id, day_utc, model_key, path_context_id, branch_scope,
               input_tokens, cached_input_tokens, cache_write_input_tokens,
               output_tokens, reasoning_output_tokens, total_tokens, estimated_cost_text,
               cost_status, pricing_resolution_method, cost_projection_version, updated_at_utc)
             select session_row_id, strftime('%Y-%m-%d', occurred_at_utc),
               coalesce(model, ''), path_context_id, branch_scope,
               sum(input_tokens), sum(cached_input_tokens), sum(cache_write_input_tokens),
               sum(output_tokens), sum(reasoning_output_tokens), sum(input_tokens + output_tokens),
               null, 'unknown', 'pending_history', ?, ?
             from usage_events where session_row_id = ?
               and strftime('%Y-%m-%d', occurred_at_utc) is not null
             group by session_row_id, strftime('%Y-%m-%d', occurred_at_utc),
               coalesce(model, ''), path_context_id, branch_scope",
        )?
        .execute(params![USAGE_COST_PROJECTION_VERSION, now, id])?;
        conn.prepare_cached(
            "update sessions set usage_local_event_count = (
               select count(*) from usage_events where session_row_id = ? and branch_scope = 'local'
             ) where id = ?",
        )?
        .execute(params![id, id])?;
        conn.prepare_cached(
            "delete from usage_cost_dirty_partitions where session_id = ?
               and not exists (select 1 from usage_session_daily daily
                 where daily.session_id = usage_cost_dirty_partitions.session_id
                   and daily.day_utc = usage_cost_dirty_partitions.day_utc
                   and daily.model_key = usage_cost_dirty_partitions.model_key)",
        )?
        .execute([id])?;
        conn.prepare_cached(
            "insert into usage_cost_dirty_partitions (session_id, day_utc, model_key, reason,
               target_cost_projection_version, created_at_utc, updated_at_utc)
             select distinct session_id, day_utc, model_key, 'usage_ingestion', ?, ?, ?
             from usage_session_daily where session_id = ?
             on conflict(session_id, day_utc, model_key) do update set
               target_cost_projection_version = max(usage_cost_dirty_partitions.target_cost_projection_version,
                 excluded.target_cost_projection_version),
               updated_at_utc = excluded.updated_at_utc",
        )?
        .execute(params![USAGE_COST_PROJECTION_VERSION, now, now, id])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Scan outcomes, thread names, and resolved projects

fn replace_daily_partitions(
    conn: &Connection,
    id: &str,
    partitions: &[DailyPartition],
    now: &str,
) -> StoreResult<()> {
    if !partitions.is_empty() {
        let keys = serde_json::to_string(partitions).expect("partition keys serialize");
        let chosen = "exists (select 1 from json_each(?2) j
            where json_extract(j.value, '$[0]') = day_utc
              and json_extract(j.value, '$[1]') = model_key)";
        conn.prepare_cached(&format!(
            "delete from usage_session_daily where session_id = ?1 and {chosen}"
        ))?
        .execute(params![id, keys])?;
        conn.prepare_cached(&format!(
            "insert into usage_session_daily (
               session_id, day_utc, model_key, path_context_id, branch_scope,
               input_tokens, cached_input_tokens, cache_write_input_tokens,
               output_tokens, reasoning_output_tokens, total_tokens, estimated_cost_text,
               cost_status, pricing_resolution_method, cost_projection_version, updated_at_utc)
             select * from (
               select session_row_id, strftime('%Y-%m-%d', occurred_at_utc) as day_utc,
                 coalesce(model, '') as model_key, path_context_id, branch_scope,
                 sum(input_tokens), sum(cached_input_tokens), sum(cache_write_input_tokens),
                 sum(output_tokens), sum(reasoning_output_tokens), sum(input_tokens + output_tokens),
                 null, 'unknown', 'pending_history', ?3, ?4
               from usage_events where session_row_id = ?1
                 and strftime('%Y-%m-%d', occurred_at_utc) is not null
               group by session_row_id, strftime('%Y-%m-%d', occurred_at_utc),
                 coalesce(model, ''), path_context_id, branch_scope
             ) where {chosen}"
        ))?
        .execute(params![id, keys, USAGE_COST_PROJECTION_VERSION, now])?;
        conn.prepare_cached(&format!(
            "insert into usage_cost_dirty_partitions (session_id, day_utc, model_key, reason,
               target_cost_projection_version, created_at_utc, updated_at_utc)
             select distinct session_id, day_utc, model_key, 'usage_ingestion', ?3, ?4, ?4
             from usage_session_daily where session_id = ?1 and {chosen}
             on conflict(session_id, day_utc, model_key) do update set
               target_cost_projection_version = max(usage_cost_dirty_partitions.target_cost_projection_version,
                 excluded.target_cost_projection_version),
               updated_at_utc = excluded.updated_at_utc"
        ))?
        .execute(params![id, keys, USAGE_COST_PROJECTION_VERSION, now])?;
    }
    conn.prepare_cached(
        "update sessions set usage_local_event_count = (
           select count(*) from usage_events where session_row_id = ? and branch_scope = 'local'
         ) where id = ?",
    )?
    .execute(params![id, id])?;
    conn.prepare_cached(
        "delete from usage_cost_dirty_partitions where session_id = ?
           and not exists (select 1 from usage_session_daily daily
             where daily.session_id = usage_cost_dirty_partitions.session_id
               and daily.day_utc = usage_cost_dirty_partitions.day_utc
               and daily.model_key = usage_cost_dirty_partitions.model_key)",
    )?
    .execute([id])?;
    Ok(())
}

fn status_index(status: &str) -> i32 {
    match status {
        "available" => 0,
        "missing" => 1,
        "path_unreachable" => 2,
        "parse_error" => 3,
        "permission_denied" => 4,
        "unsupported_format" => 5,
        _ => 6,
    }
}

/// `'source-status:${p.normalize(sourcePath).toLowerCase()}'`, keeping the
/// case where the host's paths are case-sensitive: there, case-variant paths
/// are different files. Windows ids stay lower-case, as existing rows have them.
pub fn source_status_id(source_path: &str) -> String {
    let normalized = normalize_windows_path(source_path);
    if HOST_PATHS_ARE_CASE_SENSITIVE {
        format!("source-status:{normalized}")
    } else {
        format!("source-status:{}", to_lower(&normalized))
    }
}

/// Placeholder row for a source that produced no session. Codex keeps the
/// viewer's form; other harnesses are namespaced like their session rows.
fn placeholder_id(harness: &str, source_path: &str) -> String {
    let id = source_status_id(source_path);
    if harness == "codex" {
        id
    } else {
        format!("{harness}:{id}")
    }
}

fn source_type_label(source_path: &str) -> &'static str {
    if source_path.starts_with("\\\\wsl") || source_path.contains("/home/") {
        "wsl"
    } else {
        "windows"
    }
}

/// One parsed file's follow-up work. Resolution (including git and WSL)
/// finishes before the writer starts. Only indexed, bounded lookups join it.
pub(crate) struct FileMetadata {
    applied: super::ApplySummary,
    project: Option<ProjectHints>,
    name: Option<ThreadName>,
    status: Option<SourceStatus>,
    bytes: u64,
}

impl FileMetadata {
    pub fn new(
        status: SourceStatus,
        project: Option<ProjectHints>,
        name: Option<ThreadName>,
    ) -> StoreResult<Self> {
        let bytes = serde_json::to_vec(&(&project, &name, &status))
            .map_err(|e| StoreError::Io(std::io::Error::other(e)))?
            .len() as u64;
        Ok(Self {
            status: Some(status),
            project,
            name,
            bytes,
            applied: Default::default(),
        })
    }

    fn try_join(
        &mut self,
        conn: &Connection,
        cost: super::write_budget::UnitCost,
    ) -> StoreResult<()> {
        use super::write_budget::{ADMIT_MAX_BYTES, UnitCost, current_budget, transaction_started};
        let UnitCost::Small { bytes } = cost else {
            return Ok(());
        };
        let Some(started) = transaction_started(conn) else {
            return Ok(());
        };
        if started.elapsed() >= current_budget().soft / 2
            || bytes.saturating_add(self.bytes) > ADMIT_MAX_BYTES
            || self
                .project
                .as_ref()
                .is_some_and(|p| p.sessions.len() > 1 || p.hints.len() > 1)
        {
            return Ok(());
        }
        let Some(status) = &self.status else {
            return Ok(());
        };
        // A path may also be another row's alias. Keep unusual fan-out
        // on the ordinary chunked path instead of extending the lock.
        let many: bool = conn.prepare_cached(
            "select exists(select 1 from sessions where harness=?1 and source_file_path=?2 limit 1 offset 4)
                 or exists(select 1 from sessions where harness=?1 and source_file_unc_path=?2 limit 1 offset 4)"
        )?.query_row(params![status.harness,status.path], |row| row.get(0))?;
        if !many && started.elapsed() < current_budget().soft / 2 {
            self.apply(conn, MetadataWrite::Session)?;
        }
        Ok(())
    }

    pub fn finish(mut self, conn: &Connection) -> StoreResult<super::ApplySummary> {
        self.apply(conn, MetadataWrite::Separate)?;
        Ok(self.applied)
    }

    fn apply(&mut self, conn: &Connection, mode: MetadataWrite) -> StoreResult<()> {
        if let Some(hints) = self.project.take() {
            self.applied.project_updates = project_hints_with(
                mode,
                conn,
                &hints.harness,
                &hints.sessions,
                &hints.hints,
                None,
            )?;
        }
        if let Some(name) = self.name.take() {
            self.applied.thread_names_changed = thread_names_with(mode, conn, &[name], None)?;
        }
        if let Some(status) = self.status.take() {
            apply_source_statuses_with(conn, &[status], None, None, mode)?;
            self.applied.statuses = 1;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum MetadataWrite {
    Separate,
    Session,
}

impl MetadataWrite {
    fn write<U>(
        self,
        conn: &Connection,
        phase: &'static str,
        max_units: usize,
        plan: impl FnOnce() -> StoreResult<Vec<U>>,
        mut apply: impl FnMut(U) -> StoreResult<()>,
    ) -> StoreResult<()> {
        match self {
            Self::Separate => {
                super::write_budget::write_planned(conn, phase, max_units, plan, apply)
            }
            Self::Session => {
                debug_assert!(!conn.is_autocommit());
                for unit in plan()? {
                    super::write_budget::check_control()?;
                    apply(unit)?;
                }
                Ok(())
            }
        }
    }
}

/// `_upsertScanStatusesOnly`, in its own transaction.
pub fn apply_source_statuses(conn: &Connection, statuses: &[SourceStatus]) -> StoreResult<()> {
    apply_source_statuses_versioned(conn, statuses, None)
}

/// Stored rows of the scanned sources, by canonical path, as loaded before a
/// scan. Decides which reported statuses cannot change a stored row.
pub struct StatusIndex {
    rows: HashMap<String, Vec<StatusRow>>,
}

struct StatusRow {
    source_path: String,
    unc_path: Option<String>,
    scan_status: String,
    source_state: String,
    parse_status: Option<String>,
}

impl StatusIndex {
    pub fn new(cached: &[CachedSource]) -> Self {
        let mut rows: HashMap<String, Vec<StatusRow>> = HashMap::new();
        for source in cached {
            let mut keys = vec![canonical_scan_path(&source.source_path)];
            if let Some(unc) = &source.unc_path {
                keys.push(canonical_scan_path(unc));
            }
            keys.dedup();
            for key in keys {
                rows.entry(key).or_default().push(StatusRow {
                    source_path: source.source_path.clone(),
                    unc_path: source.unc_path.clone(),
                    scan_status: source.scan_status.clone(),
                    source_state: source.source_state.clone(),
                    parse_status: source.parse_status.clone(),
                });
            }
        }
        Self { rows }
    }

    /// True when applying `status` would leave every stored row unchanged
    /// and insert no placeholder, judged from the rows as they were loaded.
    pub fn is_unchanged(&self, status: &SourceStatus) -> bool {
        let Some(rows) = self.rows.get(&canonical_scan_path(&status.path)) else {
            return false;
        };
        let matches = rows.iter().all(|row| {
            row.scan_status == status.status
                && row.source_state == status.state
                && (status.status != "parse_error"
                    || row.parse_status.as_deref() == Some("parse_error"))
        });
        // Other statuses insert a placeholder unless a row has the exact path.
        let placeholder_free = matches!(
            status.status.as_str(),
            "available" | "missing" | "path_unreachable"
        ) || rows.iter().any(|row| {
            row.source_path == status.path || row.unc_path.as_deref() == Some(&status.path)
        });
        matches && placeholder_free
    }
}

/// [`apply_source_statuses`] for a scan that knows which statuses leave the
/// stored rows unchanged (`unchanged[i]` for `statuses[i]`). Those still take
/// part in hub delivery; unchanged statuses skip the indexed
/// membership lookups that match statuses to rows. Only pass `true`
/// for statuses judged against rows this scan has not written since.
pub fn apply_scanned_source_statuses(
    conn: &Connection,
    statuses: &[SourceStatus],
    unchanged: &[bool],
) -> StoreResult<()> {
    assert_eq!(statuses.len(), unchanged.len());
    apply_source_statuses_with(
        conn,
        statuses,
        Some(unchanged),
        None,
        MetadataWrite::Separate,
    )
}

pub(crate) fn apply_source_statuses_versioned(
    conn: &Connection,
    statuses: &[SourceStatus],
    version: Option<u32>,
) -> StoreResult<()> {
    apply_source_statuses_with(conn, statuses, None, version, MetadataWrite::Separate)
}

fn apply_source_statuses_with(
    conn: &Connection,
    statuses: &[SourceStatus],
    unchanged: Option<&[bool]>,
    version: Option<u32>,
    mode: MetadataWrite,
) -> StoreResult<()> {
    enum StatusUnit {
        Row(String, SourceStatus, bool),
        Deliver(SourceStatus, Option<hub_client::StatusPlanCommit>),
        Memo(hub_client::StatusPlanCommit),
    }
    let _phase = super::write_budget::write_phase("statuses");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    if statuses.is_empty() {
        return Ok(());
    }
    let unchanged_at = |index: usize| unchanged.is_some_and(|flags| flags[index]);
    let mut ordered: Vec<(&SourceStatus, bool)> = statuses
        .iter()
        .enumerate()
        .map(|(index, status)| (status, unchanged_at(index)))
        .collect();
    ordered.sort_by(|(left, _), (right, _)| {
        compare_utf16(
            &canonical_scan_path(&left.path),
            &canonical_scan_path(&right.path),
        )
        .then_with(|| status_index(&left.status).cmp(&status_index(&right.status)))
    });
    // Last status for each exact (harness,path), matching temp-table replacement.
    let mut unique = BTreeMap::new();
    for (index, (status, unchanged)) in ordered.into_iter().enumerate() {
        unique.insert(
            (status.harness.clone(), status.path.clone()),
            (index, status, unchanged),
        );
    }
    let now = DartDateTime::now().to_iso8601();
    mode.write(
        conn,
        "statuses",
        500,
        || {
            // Resolve only applied sources using the two physical-path indexes.
            // UNION deduplicates rows whose two paths match. Exact BINARY path
            // comparisons and rowid order preserve the old membership map.
            type Stored = (i64, String, Option<String>, Option<String>, Option<String>);
            let mut members: HashMap<(String, String), Vec<Stored>> = HashMap::new();
            let mut statement = conn.prepare_cached(
                "select rowid,id,scan_status,source_state,parse_status from sessions
                 where harness=?1 and source_file_path=?2
                 union
                 select rowid,id,scan_status,source_state,parse_status from sessions
                 where harness=?1 and source_file_unc_path=?2
                 order by 1",
            )?;
            for (key, (_, _, unchanged)) in &unique {
                if *unchanged {
                    continue;
                }
                let rows = statement
                    .query_map(params![key.0, key.1], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .collect::<Result<Vec<Stored>, _>>()?;
                if !rows.is_empty() {
                    members.insert(key.clone(), rows);
                }
            }
            let mut changes = BTreeMap::new();
            let mut placeholders = Vec::new();
            for (key, (index, status, unchanged)) in &unique {
                if *unchanged {
                    continue;
                }
                match members.get(key) {
                    Some(rows) => {
                        for (rowid, id, scan, state, parse) in rows {
                            if scan.as_deref() != Some(&status.status)
                                || state.as_deref() != Some(&status.state)
                                || (status.status == "parse_error"
                                    && parse.as_deref() != Some("parse_error"))
                            {
                                changes.insert(
                                    *rowid,
                                    (id.clone(), (*status).clone(), Some(false), None::<bool>),
                                );
                            }
                        }
                    }
                    None if !matches!(
                        status.status.as_str(),
                        "available" | "missing" | "path_unreachable"
                    ) =>
                    {
                        let id = placeholder_id(&status.harness, &status.path);
                        placeholders
                            .push((*index, (id, (*status).clone(), Some(true), None::<bool>)));
                    }
                    None => {}
                }
            }
            let mut units: Vec<_> = changes
                .into_values()
                .map(|(id, status, placeholder, _)| {
                    StatusUnit::Row(id, status, placeholder == Some(true))
                })
                .collect();
            // Base UPDATE FROM applies existing rows in table/rowid order.
            // Its later temp-table scan inserts missing placeholders in last
            // INSERT OR REPLACE order, which need not be ID or harness order.
            // Rowids order the plan only; writes still use stable primary IDs.
            placeholders.sort_by_key(|(index, _)| *index);
            units.extend(
                placeholders
                    .into_iter()
                    .map(|(_, (id, status, placeholder, _))| {
                        StatusUnit::Row(id, status, placeholder == Some(true))
                    }),
            );
            // Local status priority and hub delivery order are different base
            // contracts. Deliver original inputs, independently of local work.
            if hub_client::queue_enabled(conn)? {
                let pending: Vec<_> = statuses.iter().collect();
                let records: Vec<_> = pending
                    .iter()
                    .map(|status| Record::SourceStatus((*status).clone()))
                    .collect();
                let (delivery, memo) = if unchanged.is_some() {
                    hub_client::plan_scanned_status_delivery(conn, &records, version)?
                } else {
                    (hub_client::plan_delivery(conn, &records, version)?, None)
                };
                for (status, deliver) in pending.into_iter().zip(delivery) {
                    if deliver {
                        units.push(StatusUnit::Deliver(status.clone(), None));
                    }
                }
                if let Some(memo) = memo {
                    // Keep the memo with the final delivery even when it falls
                    // exactly on the 500-unit boundary. A separate final unit
                    // could otherwise commit in the following transaction.
                    if let Some(StatusUnit::Deliver(_, final_memo)) = units.last_mut() {
                        *final_memo = Some(memo);
                    } else {
                        units.push(StatusUnit::Memo(memo));
                    }
                }
            }
            Ok(units)
        },
        |unit| {
            if let StatusUnit::Memo(memo) = unit {
                return hub_client::commit_status_plan(conn, memo);
            }
            #[cfg(feature = "test-hooks")]
            hub_client::test_hooks::before_status_unit()?;
            let (id, status, placeholder) = match unit {
                StatusUnit::Row(id, status, placeholder) => (id, status, placeholder),
                StatusUnit::Deliver(status, memo) => {
                    enqueue_for_version(conn, Record::SourceStatus(status), &now, version)?;
                    if let Some(memo) = memo {
                        hub_client::commit_status_plan(conn, memo)?;
                    }
                    return Ok(());
                }
                StatusUnit::Memo(_) => unreachable!("memo was applied above"),
            };
            if placeholder {
                conn.prepare_cached("insert into sessions (id,source_type,source_file_path,display_path,platform_path,
                scan_status,source_state,parse_status,created_at_utc,updated_at_utc,last_scanned_utc,harness)
                values (?1,?2,?3,?3,?3,?4,?5,?6,?7,?7,?7,?8)
                on conflict(id) do update set scan_status=excluded.scan_status,source_state=excluded.source_state,
                    updated_at_utc=excluded.updated_at_utc,last_scanned_utc=excluded.last_scanned_utc
                where sessions.scan_status is not excluded.scan_status or sessions.source_state is not excluded.source_state")?
                .execute(params![id,status.environment.as_deref().unwrap_or_else(|| source_type_label(&status.path)),status.path,
                    status.status,status.state,if status.status == "parse_error" {"parse_error"} else {"available"},now,status.harness])?;
            } else {
                conn.prepare_cached(
                    "update sessions set scan_status=?1,source_state=?2,
                parse_status=case when ?1='parse_error' then 'parse_error' else parse_status end,
                updated_at_utc=case when ?1='available' then updated_at_utc else ?3 end,
                last_scanned_utc=case when ?1='available' then last_scanned_utc else ?3 end
                where id=?4 and harness=?5 and (source_file_path=?6 or source_file_unc_path=?6)
                    and (scan_status is not ?1 or source_state is not ?2
                    or (?1='parse_error' and parse_status is not 'parse_error'))",
                )?
                .execute(params![
                    status.status,
                    status.state,
                    now,
                    id,
                    status.harness,
                    status.path
                ])?;
            }
            Ok(())
        },
    )
}

/// `_applySessionIndexThreadNames`.
pub fn apply_thread_names(conn: &Connection, names: &[ThreadName]) -> StoreResult<usize> {
    apply_thread_names_versioned(conn, names, None)
}

pub(crate) fn apply_thread_names_versioned(
    conn: &Connection,
    names: &[ThreadName],
    version: Option<u32>,
) -> StoreResult<usize> {
    thread_names_with(MetadataWrite::Separate, conn, names, version)
}

fn thread_names_with(
    mode: MetadataWrite,
    conn: &Connection,
    names: &[ThreadName],
    version: Option<u32>,
) -> StoreResult<usize> {
    let _phase = super::write_budget::write_phase("thread_names");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    if names.is_empty() {
        return Ok(0);
    }
    let now = DartDateTime::now().to_iso8601();
    let changed = std::cell::RefCell::new(HashSet::new());
    mode.write(
        conn,
        "thread_names",
        500,
        || {
            let pending: Vec<_> = names
                .iter()
                .filter(|entry| !trim(&entry.thread_name).is_empty())
                .collect();
            let records: Vec<_> = pending
                .iter()
                .map(|entry| Record::ThreadName((*entry).clone()))
                .collect();
            let delivery = hub_client::plan_delivery(conn, &records, version)?;
            let mut predicted = HashMap::new();
            let mut units = Vec::new();
            for (entry, deliver) in pending.into_iter().zip(delivery) {
                let name = trim(&entry.thread_name);
                let rows: Vec<(String, Option<String>)> = conn.prepare_cached("select id,thread_name from sessions where session_id=? and harness=? order by rowid")?
                    .query_map(params![entry.session_id,entry.harness], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_,_>>()?;
                for (id, current) in rows {
                    let previous = predicted.entry(id.clone()).or_insert(current);
                    if previous.as_deref().unwrap_or("") != name {
                        *previous = Some(name.to_owned());
                        units.push((Some(id), entry.clone()));
                    }
                }
                if deliver {
                    units.push((None, entry.clone()));
                }
            }
            Ok(units)
        },
        |(id, entry)| {
            if let Some(id) = id {
                let count = conn.prepare_cached("update sessions set thread_name=?1 where id=?2 and harness=?3 and session_id=?4 and coalesce(thread_name,'')<>?1")?
                    .execute(params![trim(&entry.thread_name),id,entry.harness,entry.session_id])?;
                if count > 0 {
                    changed.borrow_mut().insert(id);
                }
            } else {
                enqueue_for_version(conn, Record::ThreadName(entry), &now, version)?;
            }
            Ok(())
        },
    )?;
    Ok(changed.into_inner().len())
}

/// The project name a resolver already found for a stored WSL session whose
/// working directory is still `working_directory`, so a reingest can keep it
/// without asking WSL again. `None` for a folder-name fallback (`project_refined
/// = 0`), which must be resolved again.
pub fn stored_refined_project(
    conn: &Connection,
    session: &SessionRef,
    harness: &str,
    working_directory: &str,
) -> StoreResult<Option<String>> {
    let id = session_row_id(harness, session.session_id.as_deref(), &session.source_path);
    Ok(conn
        .prepare_cached(
            "select p.name from sessions s join projects p on p.id = s.detected_project_id
             where s.id = ? and s.source_type = 'wsl' and s.project_refined = 1
               and s.working_directory_display = ?",
        )?
        .query_row(params![id, working_directory], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .filter(|name| !trim(name).is_empty()))
}

/// `_applyResolvedProjectsForParsedCandidates`: re-resolve the detected
/// project of the listed sessions with names found on the source machine.
pub fn apply_project_hints(
    conn: &Connection,
    harness: &str,
    sessions: &[SessionRef],
    hints: &[ProjectHint],
) -> StoreResult<usize> {
    apply_project_hints_versioned(conn, harness, sessions, hints, None)
}

pub(crate) fn apply_project_hints_versioned(
    conn: &Connection,
    harness: &str,
    sessions: &[SessionRef],
    hints: &[ProjectHint],
    version: Option<u32>,
) -> StoreResult<usize> {
    project_hints_with(
        MetadataWrite::Separate,
        conn,
        harness,
        sessions,
        hints,
        version,
    )
}

fn project_hints_with(
    mode: MetadataWrite,
    conn: &Connection,
    harness: &str,
    sessions: &[SessionRef],
    hints: &[ProjectHint],
    version: Option<u32>,
) -> StoreResult<usize> {
    let _phase = super::write_budget::write_phase("project_hints");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    let resolver = ProjectResolver::new(
        hints
            .iter()
            .map(|hint| (hint.working_directory.clone(), hint.project_name.clone())),
    );
    let mut ids: Vec<String> = Vec::new();
    for session in sessions {
        let id = session_row_id(harness, session.session_id.as_deref(), &session.source_path);
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Ok(0);
    }
    let now = DartDateTime::now().to_iso8601();
    let mut changed = 0;
    mode.write(
        conn,
        "project_hints",
        250,
        || {
            let mut rows = Vec::new();
            // Base discovers rows via IN lookups in each 500-reference group,
            // rather than applying them in reference input order (F7 audit).
            // Keep that query order while retaining the original hub packet.
            let mut ordered_ids = Vec::new();
            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                ordered_ids.extend(conn.prepare(&format!(
                    "select id, working_directory_display, source_type from sessions where id in ({placeholders})"
                ))?.query_map(params_from_iter(chunk.iter()), |row| row.get::<_,String>(0))?
                    .collect::<Result<Vec<_>,_>>()?);
            }
            for id in &ordered_ids {
                type CurrentProject = (
                    Option<String>,
                    String,
                    Option<String>,
                    bool,
                    bool,
                    Option<String>,
                );
                let current: Option<CurrentProject> = conn.prepare_cached(
                "select s.working_directory_display,s.source_type,p.name,s.project_refined,coalesce(s.project_override,0),s.project_name_snapshot from sessions s
                 left join projects p on p.id=s.detected_project_id where s.id=?")?
                .query_row([id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?))).optional()?;
                let Some((directory, environment, current, refined, manual, displayed)) = current
                else {
                    continue;
                };
                let source_type =
                    SourceType::from_wire(&environment).unwrap_or(SourceType::Windows);
                if let Some((name, new_refined)) =
                    resolver.resolve_marked(directory.as_deref(), source_type)
                {
                    let name = trim(&name).to_owned();
                    if !name.is_empty()
                        && (current.as_deref() != Some(&name)
                            || refined != new_refined
                            || (!manual && displayed.as_deref() != Some(&name)))
                    {
                        rows.push(Some((
                            id.clone(),
                            directory,
                            environment,
                            name,
                            new_refined,
                        )));
                    }
                }
            }
            if hub_client::queue_enabled(conn)? {
                // Preserve the original whole packet, including absent refs,
                // duplicates, unresolved hints and their order (CXV-180 F1).
                // Delivery is its own bounded unit, even with no local changes.
                rows.push(None);
            }
            Ok(rows)
        },
        |unit| {
            let Some((id, directory, environment, name, refined)) = unit else {
                enqueue_for_version(
                    conn,
                    Record::ProjectHints(ProjectHints {
                        harness: harness.to_owned(),
                        sessions: sessions.to_vec(),
                        hints: hints.to_vec(),
                    }),
                    &now,
                    version,
                )?;
                return Ok(());
            };
            // A hint planned solely for an automatic display refresh may have
            // become a no-op after a viewer override. Check before even the
            // project upsert (which also changes its clock/sequence).
            let eligible: bool = conn.prepare_cached("select exists(select 1 from sessions s
                left join projects p on p.id=s.detected_project_id
                where s.id=?1 and s.working_directory_display is ?2 and s.source_type=?3
                    and (p.name collate binary is not ?4 or coalesce(s.project_refined,0)<>?5
                        or (coalesce(s.project_override,0)=0 and s.project_name_snapshot collate binary is not ?4)))")?
                .query_row(params![id,directory,environment,name,refined], |row| row.get(0))?;
            if !eligible {
                return Ok(());
            }
            let project_id = upsert_auto_project(conn, &name, &now)?;
            let count = conn.prepare_cached("update sessions set detected_project_id=?1,project_refined=?2,updated_at_utc=?3
            where id=?4 and working_directory_display is ?5 and source_type=?6
                and (detected_project_id is not ?1 or project_refined is not ?2 or (coalesce(project_override,0)=0 and project_name_snapshot is not ?7))")?
            .execute(params![project_id,refined,now,id,directory,environment,name])?;
            if count > 0 {
                refresh_session_project(conn, &id)?;
                changed += 1;
            }
            Ok(())
        },
    )?;
    Ok(changed)
}

/// A stored session without an automatic project.
pub struct ProjectBackfillCandidate {
    pub id: String,
    pub working_directory: String,
    pub source_type: SourceType,
}

const PROJECT_BACKFILL_CANDIDATES: &str = "select id, working_directory_display, source_type
     from sessions
     where (detected_project_id is null
         or (coalesce(project_override, 0) = 0 and coalesce(trim(project_name_snapshot), '') = ''))
       and coalesce(trim(working_directory_display), '') <> ''
       and parse_status = 'available' and scan_status = 'available'
     order by id";

/// Sessions of any harness that `apply_project_backfill` would assign.
pub fn project_backfill_candidates(
    conn: &Connection,
) -> StoreResult<Vec<ProjectBackfillCandidate>> {
    project_backfill_candidates_since(conn, None)
}

/// [`project_backfill_candidates`] among rows changed after `since`.
pub fn project_backfill_candidates_since(
    conn: &Connection,
    since: Option<i64>,
) -> StoreResult<Vec<ProjectBackfillCandidate>> {
    let sql = match since {
        None => PROJECT_BACKFILL_CANDIDATES.to_owned(),
        Some(_) => PROJECT_BACKFILL_CANDIDATES.replacen(
            "where (",
            &format!("where {CHANGED_SINCE} and ("),
            1,
        ),
    };
    let mut statement = conn.prepare(&sql)?;
    let params: Vec<i64> = since.into_iter().collect();
    let rows = statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            Ok(ProjectBackfillCandidate {
                id: row.get(0)?,
                working_directory: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                source_type: row
                    .get::<_, Option<String>>(2)?
                    .as_deref()
                    .and_then(SourceType::from_wire)
                    .unwrap_or(SourceType::Windows),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// `_backfillAutomaticProjects`: assign an automatic project to every
/// candidate, preferring names resolved on this machine. Candidate predicates
/// are checked again by indexed ID under the write lock.
pub fn apply_project_backfill(conn: &Connection, hints: &[ProjectHint]) -> StoreResult<usize> {
    let _phase = super::write_budget::write_phase("project_backfill");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    let resolver = ProjectResolver::new(
        hints
            .iter()
            .map(|hint| (hint.working_directory.clone(), hint.project_name.clone())),
    );
    let now = DartDateTime::now().to_iso8601();
    let mut updated = 0;
    super::write_budget::write_planned(
        conn,
        "project_backfill",
        250,
        || {
            hub_client::queue_enabled(conn)?;
            let mut units = Vec::new();
            for candidate in project_backfill_candidates(conn)? {
                if let Some((name, refined)) = resolver
                    .resolve_marked(Some(&candidate.working_directory), candidate.source_type)
                {
                    let name = trim(&name).to_owned();
                    if !name.is_empty() {
                        units.push((candidate, name, refined));
                    }
                }
            }
            Ok(units)
        },
        |(candidate, name, refined)| {
            // The viewer may have removed a pending row from candidacy. Guard
            // every effect, including creating/updating the project (F8).
            let eligible: bool = conn.prepare_cached("select exists(select 1 from sessions
                where id=?1 and working_directory_display=?2 and source_type=?3
                    and (detected_project_id is null or (coalesce(project_override,0)=0 and coalesce(trim(project_name_snapshot),'')=''))
                    and parse_status='available' and scan_status='available')")?
                .query_row(params![candidate.id,candidate.working_directory,candidate.source_type.wire_name()], |row| row.get(0))?;
            if !eligible {
                return Ok(());
            }
            let project = upsert_auto_project(conn, &name, &now)?;
            let count = conn.prepare_cached("update sessions set detected_project_id=?1,project_refined=?2,updated_at_utc=?3
            where id=?4 and working_directory_display=?5 and source_type=?6
                and (detected_project_id is null or (coalesce(project_override,0)=0 and coalesce(trim(project_name_snapshot),'')=''))
                and parse_status='available' and scan_status='available'")?
            .execute(params![project,refined,now,candidate.id,candidate.working_directory,candidate.source_type.wire_name()])?;
            if count > 0 {
                refresh_session_project(conn, &candidate.id)?;
                updated += 1;
            }
            Ok(())
        },
    )?;
    Ok(updated)
}

/// The session change journal's revision. Every insert or delete of a session
/// row, and every update of a column the viewer reads, increments it
/// (triggers of migrations 021 and 029). `None` without the journal.
pub fn session_revision(conn: &Connection) -> StoreResult<Option<i64>> {
    match conn
        .query_row(
            "select revision from session_change_state where id = 1",
            [],
            |row| row.get(0),
        )
        .optional()
    {
        Ok(revision) => Ok(revision),
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// A whole-table check (legacy placeholders, project backfill) that found
/// nothing at a session revision can only find something in rows changed
/// since then, which the change journal lists by revision. Later scans check
/// only those rows, and none when the revision has not moved, instead of
/// reading the whole sessions table each time.
pub const PLACEHOLDERS_CHECKED_KEY: &str = "collector.metadata_placeholders_clear_revision";
pub const PROJECT_BACKFILL_CHECKED_KEY: &str = "collector.project_backfill_clear_revision";

/// Rows to check for the check recorded under `key`, given the current
/// `revision`: `None` for every row, `Some(r)` for rows changed after `r`.
/// `r == revision` means no row needs checking.
pub fn checked_revision(
    conn: &Connection,
    key: &str,
    revision: Option<i64>,
) -> StoreResult<Option<i64>> {
    let Some(revision) = revision else {
        return Ok(None);
    };
    Ok(super::schema::metadata(conn, key)?
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|checked| *checked <= revision))
}

/// Restricts a `sessions` query to rows changed after `?1`.
const CHANGED_SINCE: &str =
    "id in (select session_id from session_changes where revision > ?1 and deleted = 0)";

/// Records that the check under `key` found nothing at `revision`, read
/// before the check ran: any later change moves the revision past it.
pub fn record_checked_revision(
    conn: &Connection,
    key: &str,
    revision: Option<i64>,
) -> StoreResult<()> {
    let Some(revision) = revision else {
        return Ok(());
    };
    let _phase = super::write_budget::write_phase("checked_revision");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    begin_write(conn)?;
    let result = (|| {
        conn.execute(
            "insert into app_metadata (key, value, updated_at_utc) values (?, ?, ?)
             on conflict(key) do update set value = excluded.value, updated_at_utc = excluded.updated_at_utc
             where value is not excluded.value",
            params![key, revision.to_string(), DartDateTime::now().to_iso8601()],
        )?;
        Ok(())
    })();
    finish(conn, result)
}

/// Sessions whose title or summary is a placeholder older viewers stored.
pub fn session_metadata_placeholder_count(conn: &Connection) -> StoreResult<i64> {
    session_metadata_placeholder_count_since(conn, None)
}

/// [`session_metadata_placeholder_count`] over rows changed after `since`.
pub fn session_metadata_placeholder_count_since(
    conn: &Connection,
    since: Option<i64>,
) -> StoreResult<i64> {
    let placeholder = "(lower(trim(coalesce(title, ''))) like '# agents.md%'
            or lower(trim(coalesce(summary, ''))) = 'auto')";
    Ok(match since {
        None => conn.query_row(
            &format!("select count(*) from sessions where {placeholder}"),
            [],
            |row| row.get(0),
        )?,
        Some(since) => conn.query_row(
            &format!("select count(*) from sessions where {CHANGED_SINCE} and {placeholder}"),
            [since],
            |row| row.get(0),
        )?,
    })
}

/// `_cleanSessionMetadataPlaceholders`.
pub fn clean_session_metadata_placeholders(conn: &Connection) -> StoreResult<()> {
    let _phase = super::write_budget::write_phase("metadata_placeholders");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    super::write_budget::write_planned(
        conn,
        "metadata_placeholders",
        500,
        || {
            hub_client::queue_enabled(conn)?;
            Ok(conn.prepare("select id from sessions where lower(trim(coalesce(title,''))) like '# agents.md%' or lower(trim(coalesce(summary,'')))='auto'")?
            .query_map([],|row|row.get::<_,String>(0))?.collect::<Result<_,_>>()?)
        },
        |id| {
            let row: Option<(i64,bool,bool)> = conn.prepare_cached("select rowid,lower(trim(coalesce(title,''))) like '# agents.md%',lower(trim(coalesce(summary,'')))='auto' from sessions where id=?")?
            .query_row([&id], |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
            if let Some((rowid, bad_title, bad_summary)) = row
                && (bad_title || bad_summary)
            {
                conn.prepare_cached("update sessions set title=case when ?1 then null else title end,summary=case when ?2 then null else summary end where id=?3")?
                    .execute(params![bad_title,bad_summary,id])?;
                conn.prepare_cached("update session_search set title=case when ?1 then '' else title end,summary=case when ?2 then '' else summary end where rowid=?3")?
                    .execute(params![bad_title,bad_summary,rowid])?;
            }
            Ok(())
        },
    )
}

/// Cached invalidation metadata for the scanner's skip decisions.
#[derive(Clone, Debug)]
pub struct CachedSource {
    pub source_path: String,
    pub unc_path: Option<String>,
    pub source_type: SourceType,
    pub scan_status: String,
    pub source_state: String,
    pub file_size: Option<i64>,
    pub modified_utc: Option<DartDateTime>,
    pub parser_version: Option<i64>,
    pub parse_status: Option<String>,
    pub parse_options_hash: Option<String>,
}

/// Written after a scan that listed every configured root and was not
/// cancelled: every reachable session file has been parsed with this parser
/// version, so a row still on an older one is outside the scanned roots or
/// unreadable, and the viewer need not wait for it.
pub const COMPLETE_CODEX_SCAN_KEY: &str = "codex_scan.completed_parser_version";

pub fn record_complete_codex_scan(conn: &Connection) -> StoreResult<()> {
    let _phase = super::write_budget::write_phase("scan_complete");
    let _lease = super::write_lease::WriteLease::acquire(conn)?;
    if super::schema::metadata(conn, COMPLETE_CODEX_SCAN_KEY)?.as_deref()
        == Some(crate::codex::parser::PARSER_VERSION.to_string().as_str())
    {
        return Ok(());
    }
    begin_write(conn)?;
    let result = (|| {
        conn.execute(
        "insert into app_metadata (key, value, updated_at_utc) values (?, ?, ?)
         on conflict(key) do update set value = excluded.value, updated_at_utc = excluded.updated_at_utc
         where value is not excluded.value",
        params![
            COMPLETE_CODEX_SCAN_KEY,
            crate::codex::parser::PARSER_VERSION.to_string(),
            DartDateTime::now().to_iso8601()
        ],
    )?;
        Ok(())
    })();
    finish(conn, result)
}

const CACHED_SOURCE_COLUMNS: &str = "source_file_path, source_file_unc_path, scan_status, file_size, modified_utc, parser_version, source_type, source_state, parse_status, parse_options_hash";

/// The cached invalidation metadata of one session row, by primary key.
pub fn cached_source_by_id(conn: &Connection, id: &str) -> StoreResult<Option<CachedSource>> {
    Ok(conn
        .prepare_cached(&format!(
            "select {CACHED_SOURCE_COLUMNS} from sessions where id = ?"
        ))?
        .query_row([id], cached_source_row)
        .optional()?)
}

/// Single-file ingest uses the path indexes, without loading every session.
pub fn cached_source_by_path(
    conn: &Connection,
    harness: &str,
    path: &str,
) -> StoreResult<Option<CachedSource>> {
    Ok(conn
        .prepare_cached(&format!(
            "select {CACHED_SOURCE_COLUMNS} from sessions where harness=?1 and source_file_path=?2
             union all
             select {CACHED_SOURCE_COLUMNS} from sessions where harness=?1 and source_file_unc_path=?2
             limit 1"
        ))?
        .query_row(params![harness, path], cached_source_row)
        .optional()?)
}

/// `_cachedSessions`, limited to one harness.
pub fn cached_sources(conn: &Connection, harness: &str) -> StoreResult<Vec<CachedSource>> {
    let mut statement = conn.prepare(&format!(
        "select {CACHED_SOURCE_COLUMNS} from sessions where harness = ?"
    ))?;
    let rows = statement
        .query_map([harness], cached_source_row)?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn cached_source_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CachedSource> {
    Ok(CachedSource {
        source_path: row.get(0)?,
        unc_path: row.get(1)?,
        source_type: row
            .get::<_, Option<String>>(6)?
            .as_deref()
            .and_then(SourceType::from_wire)
            .unwrap_or(SourceType::Windows),
        scan_status: row
            .get::<_, Option<String>>(2)?
            .unwrap_or_else(|| "available".to_owned()),
        file_size: row.get(3)?,
        modified_utc: parse_time(row.get::<_, Option<String>>(4)?.as_deref()),
        parser_version: row.get(5)?,
        source_state: row.get(7)?,
        parse_status: row.get(8)?,
        parse_options_hash: row.get(9)?,
    })
}

fn enqueue_for_version(
    conn: &Connection,
    record: Record,
    now: &str,
    version: Option<u32>,
) -> StoreResult<()> {
    match version {
        Some(version) => hub_client::enqueue_versioned(conn, record, now, version),
        None => hub_client::enqueue(conn, record, now),
    }
}
