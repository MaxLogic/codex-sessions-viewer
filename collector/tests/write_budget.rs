mod support;

use std::time::Duration;

use codex_sessions_collector::store::{
    schema::{self, StoreError},
    write_budget::{HoldStats, WriteHoldScope, write_phase},
};
use rusqlite::Connection;

// These tests assert physical elapsed-time admission decisions. Concurrent
// sibling schema bootstraps can consume the 125 ms join window even for a
// four-session fixture. Serialize fixtures; tests retain their explicit
// concurrent writer/viewer actors.
fn budget_test() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn single_file_ingest_commits_session_and_hub_bookkeeping_once() {
    use codex_sessions_collector::{
        claude::{self, parser::ClaudeOptions},
        codex::{
            self,
            parser::SourceType,
            scanner::{ScanOptions, ScanRoot},
            session_index::ThreadNameEntry,
        },
        hub_client,
        path_mapping::PathMapper,
        store::{OwnerMode, Store},
    };
    use std::io::Write;
    let _serial = budget_test();
    for harness in ["codex", "claude"] {
        let temp = support::TempDir::new("one-write");
        let db = temp.path().join("store.sqlite");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        hub_client::enable_for_collection(&db, OwnerMode::Standalone, "http://127.0.0.1:9")
            .unwrap();
        let file = temp.path().join("rollout-turn.jsonl");
        let root = ScanRoot {
            path: file.to_str().unwrap().into(),
            availability_root_path: None,
            source_type: SourceType::native(),
            source_state: "active",
        };
        let options = ScanOptions {
            roots: vec![],
            mapper: PathMapper::new(""),
            parser: Default::default(),
            parser_workers: 1,
            wsl_root_retry_delays: vec![],
            force: false,
            thread_names: [(
                "turn".into(),
                ThreadNameEntry {
                    id: "turn".into(),
                    thread_name: "Named turn".into(),
                    updated_at_utc: None,
                },
            )]
            .into(),
        };
        let collect = || {
            if harness == "codex" {
                codex::collect_file(&store, &options, &root, false)
            } else {
                claude::collect_file(
                    &store,
                    &file,
                    root.source_type,
                    &options.mapper,
                    &ClaudeOptions::default(),
                )
            }
        };
        let mut f = std::fs::File::create(&file).unwrap();
        let header = if harness == "codex" {
            serde_json::json!({"type":"session_meta","payload":{"id":"turn","cwd":"C:\\example\\project"}})
        } else {
            serde_json::json!({"type":"summary"})
        };
        writeln!(f, "{header}").unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({"type":"summary","padding":"x".repeat(1_100_000)})
        )
        .unwrap();
        for i in 1..=2 {
            let record = if harness == "codex" {
                serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt {i}")}})
            } else {
                serde_json::json!({"type":"user","entrypoint":"cli","sessionId":"turn","message":{"role":"user","content":format!("prompt {i}")}})
            };
            writeln!(f, "{record}").unwrap();
            // Refuse the last enqueue. Neither the checkpoint nor an earlier
            // queue write may leak through and make a retry skip the file.
            let pending = hub_client::pending(&store.conn).unwrap();
            store.conn.execute_batch(
                "create temp trigger refuse_status before insert on collector_upload_outbox
                 when new.record_key like 'status:%' begin select raise(abort,'fixture refused status'); end;"
            ).unwrap();
            let error = collect().unwrap_err();
            assert!(
                error.to_string().contains("fixture refused status"),
                "{error}"
            );
            assert_eq!(hub_client::pending(&store.conn).unwrap(), pending);
            assert_eq!(
                store
                    .conn
                    .query_row("select count(*) from messages", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                i - 1
            );
            store
                .conn
                .execute_batch("drop trigger refuse_status")
                .unwrap();
            let r = collect().unwrap();
            assert_eq!(
                r.write_hold.transactions, 1,
                "{harness} step {i}: {:?}",
                r.write_hold
            );
            assert_eq!(r.write_hold.over_budget, 0);
            assert_eq!((r.applied.sessions, r.applied.statuses), (1, 1));
            let actual: (i64,String,String,i64) = store.conn.query_row(
                "select message_count,scan_status,coalesce(thread_name,''),steps_since_full from sessions s join session_parse_checkpoints c on c.session_row_id=s.id",
                [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap();
            assert_eq!(
                actual,
                (
                    i,
                    "available".into(),
                    if harness == "codex" {
                        "Named turn".into()
                    } else {
                        String::new()
                    },
                    i - 1
                )
            );
            assert_eq!(
                hub_client::pending(&store.conn).unwrap(),
                if harness == "codex" { 3 + i } else { 2 }
            );
        }
        assert_eq!(collect().unwrap().write_hold.transactions, 0);
        // No headroom left for additional work: use the original writers.
        use codex_sessions_collector::store::write_budget::{WriteBudget, WriteBudgetScope};
        let _budget = WriteBudgetScope::enter(WriteBudget {
            soft: Duration::ZERO,
            ..Default::default()
        });
        writeln!(f, "{}", if harness == "codex" {
            serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"last"}})
        } else {
            serde_json::json!({"type":"user","sessionId":"turn","message":{"role":"user","content":"last"}})
        }).unwrap();
        let fallback = collect().unwrap();
        assert!(fallback.write_hold.transactions > 1);
        assert_eq!(
            (fallback.applied.sessions, fallback.applied.statuses),
            (1, 1)
        );
        drop(_budget);
        if harness == "codex" {
            // Below the resume threshold but above the Small item limit.
            drop(f);
            support::write_generated_session(&file, "turn", 257);
            let isolated = collect().unwrap();
            assert!(isolated.write_hold.transactions > 1);
            let stored: (i64, String, String) = store.conn.query_row(
                "select message_count,scan_status,thread_name from sessions where session_id='turn'",
                [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))
            ).unwrap();
            assert_eq!(stored, (257, "available".into(), "Named turn".into()));
        }
    }
}

// A fresh process isolates timing opt-in from other tests' OnceLock state.
#[test]
fn owned_transaction_lock_accounting() {
    let _serial = budget_test();
    let output = support::test_command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "owned_transaction_lock_accounting_fixture",
            "--nocapture",
        ])
        .env("CODEX_SESSIONS_COLLECTOR_TIMINGS", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("{stderr}");
    assert!(
        !stderr.contains("collector write hold exceeded hard budget"),
        "BEGIN acquisition wait cannot trigger physical budget warnings: {stderr}"
    );
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn owned_transaction_lock_accounting_fixture() {
    // A fresh child isolates timing opt-in from other tests' OnceLock state.
    if !std::env::args().any(|arg| arg == "--exact") {
        return;
    }
    use codex_sessions_collector::store::{connection, write_budget::in_write_transaction};
    use std::time::Instant;

    // Retained BEGIN row of the prior six-case matrix, with every owned-write
    // assertion. The five open-time rows were dropped by the user decision.
    const TOLERANCE_MS: f64 = 25.0;
    let temp = support::TempDir::new("begin-wait");
    let db = temp.path().join("fixture.sqlite");
    support::create_viewer_database(&db);
    connection::ensure().unwrap();
    let blocker = Connection::open(&db).unwrap();
    blocker
        .execute_batch("create table fixture(id integer)")
        .unwrap();
    blocker
        .pragma_update(None, "journal_mode", "delete")
        .unwrap();
    blocker.execute_batch("begin exclusive").unwrap();
    connection::ensure().unwrap();
    let probe = Connection::open(&db).unwrap();
    probe.busy_timeout(Duration::ZERO).unwrap();
    let try_writer = || match probe.execute_batch("begin immediate") {
        Ok(()) => {
            probe.execute_batch("rollback").unwrap();
            false
        }
        Err(error) => {
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            true
        }
    };
    assert!(try_writer(), "blocker-only control");
    let path = db.clone();
    let (go, ready) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        connection::ensure().unwrap();
        let conn = Connection::open(path).unwrap();
        let scope = WriteHoldScope::start();
        let timeout_ms = 5000;
        conn.busy_timeout(Duration::from_millis(timeout_ms))
            .unwrap();
        go.send(()).unwrap();
        let result = in_write_transaction(&conn, || {
            std::thread::sleep(Duration::from_millis(150));
            Ok(())
        });
        let ended = Instant::now();
        let restored: u32 = conn
            .query_row("pragma busy_timeout", [], |r| r.get(0))
            .unwrap();
        (result, scope.report(), ended, restored, timeout_ms)
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let start = Instant::now();
    let mut released = None;
    let mut first = None;
    let mut last = None;
    let mut samples = 0;
    let mut external_busy_samples = 0;
    while !worker.is_finished() && start.elapsed() < Duration::from_secs(10) {
        let busy = try_writer();
        let now = Instant::now();
        if busy && released.is_some() {
            first.get_or_insert(now);
            last = Some(now);
            samples += 1;
        } else if busy {
            external_busy_samples += 1;
        }
        if released.is_none() && start.elapsed() >= Duration::from_millis(1300) {
            let at = Instant::now();
            blocker.execute_batch("rollback").unwrap();
            released = Some(at);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let finished = worker.is_finished();
    if released.is_none() {
        blocker.execute_batch("rollback").unwrap();
    }
    let (result, report, ended, restored, timeout_ms) = worker.join().unwrap();
    let observed_ms = first
        .zip(last)
        .map_or(0.0, |(a, b)| b.duration_since(a).as_secs_f64() * 1000.0);
    let physical_upper_ms = released.map_or(0.0, |at| {
        ended.saturating_duration_since(at).as_secs_f64() * 1000.0
    });
    eprintln!(
        "owned_begin sqlite={} os={} success={} busy_samples={samples} external_busy_samples={external_busy_samples} observed_exclusion_ms={observed_ms:.3} physical_upper_ms={physical_upper_ms:.3} report={report:?}",
        rusqlite::version(),
        std::env::consts::OS,
        result.is_ok()
    );
    assert!(finished, "fixture deadline");
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(u64::from(restored), timeout_ms);
    assert!(
        report.max_ms + TOLERANCE_MS >= observed_ms,
        "exclusion undercount"
    );
    if physical_upper_ms + TOLERANCE_MS < 1000.0 {
        assert_eq!(report.over_budget, 0, "false physical budget breach");
    }
    assert!(samples >= 5 && observed_ms >= 100.0);
    assert!(external_busy_samples >= 5);
    assert_eq!(report.transactions, 1);
    assert!(report.max_ms < physical_upper_ms + TOLERANCE_MS);
}

#[test]
fn collector_connections_run_no_automatic_checkpoint() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = support::TempDir::new("wal_owner");
    for mode in [OwnerMode::Standalone, OwnerMode::Viewer] {
        let db = temp.path().join(format!("{mode:?}.sqlite"));
        if mode == OwnerMode::Viewer {
            support::create_viewer_database(&db);
        }
        let store = Store::open(&db, mode).unwrap();
        let automatic: u32 = store
            .conn
            .query_row("pragma wal_autocheckpoint", [], |r| r.get(0))
            .unwrap();
        assert_eq!(automatic, 0, "collector connection must own checkpoints");
    }
}

#[test]
fn commit_runs_no_checkpoint_inside_the_write_transaction() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store, wal, write_budget::in_write_transaction,
    };
    let _policy = wal::WalPolicyScope::enter(wal::WalPolicy {
        threshold_frames: u32::MAX,
        ..Default::default()
    });
    #[cfg(debug_assertions)]
    let audit = codex_sessions_collector::store::write_budget::audit::WriteAudit::start();
    let temp = support::TempDir::new("no_backfill");
    let db = temp.path().join("fixture.sqlite");
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let initial_size = std::fs::metadata(&db).unwrap().len();
    let before = wal::checkpoint_report();
    in_write_transaction(&store.conn, || {
        for index in 0..1500 {
            store.conn.execute(
                "insert into app_metadata values (?,?,'now')",
                rusqlite::params![format!("bulk-{index}"), "x".repeat(3000)],
            )?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        std::fs::metadata(&db).unwrap().len(),
        initial_size,
        "COMMIT must not backfill the main database"
    );
    let report = wal::checkpoint_report();
    assert_eq!(report.checkpoints, before.checkpoints);
    assert!(
        report.max_tx_frames >= 1000,
        "fixture must cross SQLite's automatic checkpoint threshold"
    );
    #[cfg(debug_assertions)]
    {
        audit.assert_complete();
        assert_eq!(audit.report().checkpoints_in_transaction, 0);
    }
}

#[test]
fn threshold_checkpoint_runs_after_release_and_outside_the_hold() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store, wal,
        write_budget::{WriteBudget, write_chunked},
        write_lease::WriteLease,
    };
    #[cfg(debug_assertions)]
    let audit = codex_sessions_collector::store::write_budget::audit::WriteAudit::start();
    let temp = support::TempDir::new("checkpoint_gap");
    let store = Store::open(&temp.path().join("fixture.sqlite"), OwnerMode::Standalone).unwrap();
    let _policy = wal::WalPolicyScope::enter(wal::WalPolicy {
        threshold_frames: 64,
        ..Default::default()
    });
    let _delay = wal::test_hooks::checkpoint_delay(Duration::from_millis(300));

    let hold = WriteHoldScope::for_phase("checkpoint_gap");
    let _lease = WriteLease::acquire(&store.conn).unwrap();
    let before = wal::checkpoint_report();
    let mut starts = Vec::new();
    write_chunked(
        &store.conn,
        "checkpoint_gap",
        WriteBudget {
            soft: Duration::ZERO,
            ..Default::default()
        },
        1,
        0..2,
        || {
            starts.push(std::time::Instant::now());
            Ok(())
        },
        |_, index| {
            for row in 0..80 {
                store.conn.execute(
                    "insert into app_metadata values (?,?,'now')",
                    rusqlite::params![format!("delay-{index}-{row}"), "x".repeat(3000)],
                )?;
            }
            Ok(())
        },
    )
    .unwrap();
    let report = wal::checkpoint_report();
    assert_eq!(
        report.complete - before.complete,
        2,
        "both chunks must reach the explicit checkpoint path"
    );
    assert!(report.total_ms - before.total_ms >= 600.0);
    assert!(std::fs::metadata(&store.path).unwrap().len() > 4096);
    assert!(
        hold.report().max_ms < 300.0,
        "checkpoint delay must not enter hold samples"
    );
    assert!(starts[1].duration_since(starts[0]) >= Duration::from_millis(300));
    #[cfg(debug_assertions)]
    {
        audit.assert_complete();
        assert_eq!(audit.report().checkpoints_in_transaction, 0);
    }
}

#[test]
fn wal_stays_bounded_across_many_transactions() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store, wal,
        write_budget::{WriteBudget, write_chunked},
        write_lease::WriteLease,
    };
    let _policy = wal::WalPolicyScope::enter(wal::WalPolicy {
        threshold_frames: 64,
        ..Default::default()
    });
    let temp = support::TempDir::new("wal_bound");
    let db = temp.path().join("fixture.sqlite");
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let _lease = WriteLease::acquire(&store.conn).unwrap();
    write_chunked(
        &store.conn,
        "wal_bound",
        WriteBudget {
            soft: Duration::ZERO,
            gap: Duration::ZERO,
            ..Default::default()
        },
        1,
        0..50,
        || Ok(()),
        |_, index| {
            for row in 0..20 {
                store.conn.execute(
                    "insert into app_metadata values (?,?,'now')",
                    rusqlite::params![format!("bound-{index}-{row}"), "x".repeat(3000)],
                )?;
            }
            Ok(())
        },
    )
    .unwrap();
    let report = wal::checkpoint_report();
    assert!(report.checkpoints > 0);
    assert!(report.max_wal_frames <= 63 + report.max_tx_frames);
    let page_size: u32 = store
        .conn
        .query_row("pragma page_size", [], |r| r.get(0))
        .unwrap();
    assert!(
        std::fs::metadata(format!("{}-wal", db.display()))
            .unwrap()
            .len()
            <= 32 + u64::from(63 + report.max_tx_frames) * (u64::from(page_size) + 24)
    );
}

#[test]
fn idle_memoized_status_scan_has_no_write_transaction() {
    let _serial = budget_test();
    use codex_sessions_collector::{
        contract::SourceStatus,
        hub_client,
        store::{OwnerMode, Store, writer},
    };
    let temp = support::TempDir::new("idle_memo");
    let db = temp.path().join("test.sqlite");
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    hub_client::enable_for_collection(&db, OwnerMode::Standalone, "http://127.0.0.1:1").unwrap();
    let statuses = [SourceStatus {
        harness: "codex".to_owned(),
        path: "C:/idle.jsonl".to_owned(),
        environment: Some("windows".to_owned()),
        status: "available".to_owned(),
        state: "active".to_owned(),
        message: None,
    }];
    writer::apply_scanned_source_statuses(&store.conn, &statuses, &[false]).unwrap();
    let hold = WriteHoldScope::for_phase("statuses");
    writer::apply_scanned_source_statuses(&store.conn, &statuses, &[false]).unwrap();
    assert_eq!(hold.report().transactions, 0);
}

#[test]
fn a_context_changed_between_plan_and_lock_falls_back() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        writer::{self, SessionPreparationScope},
    };
    let temp = support::TempDir::new("stale_context");
    let store = Store::open(&temp.path().join("test.sqlite"), OwnerMode::Standalone).unwrap();
    let snapshot = support::sample_snapshot("context");
    writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
    let old: i64 = store
        .conn
        .query_row(
            "select path_context_id from usage_events limit 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let scope = SessionPreparationScope::enter(None, |conn| {
        assert!(conn.is_autocommit());
        conn.execute_batch(
            "pragma foreign_keys=off;
            create temp table recreated_context as select * from usage_path_contexts;
            update recreated_context set id=id+1000;
            delete from usage_path_context_aliases; delete from usage_path_contexts;
            insert into usage_path_contexts select * from recreated_context;
            drop table recreated_context; pragma foreign_keys=on;",
        )
        .unwrap();
    });
    writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
    assert_eq!(scope.fallbacks(), 1);
    drop(scope);
    let ids: Vec<i64> = store
        .conn
        .prepare("select path_context_id from usage_events")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids, vec![old + 1000; 2]);
    let digest: String = store
        .conn
        .query_row("select content_hash from sessions", [], |r| r.get(0))
        .unwrap();
    // Force the ordinary in-lock build with the authoritative new context id.
    let scope = SessionPreparationScope::enter(Some(0), |_| {});
    writer::apply_session_batch(&store.conn, vec![snapshot]).unwrap();
    assert_eq!(scope.fallbacks(), 0);
    let fresh: String = store
        .conn
        .query_row("select content_hash from sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(digest, fresh);
    let violations: i64 = store
        .conn
        .query_row("select count(*) from pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
}

#[test]
fn a_stored_digest_changed_between_plan_and_lock_rewrites_rows() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        writer::{self, SessionPreparationScope},
    };
    let temp = support::TempDir::new("stale_digest");
    let store = Store::open(&temp.path().join("test.sqlite"), OwnerMode::Standalone).unwrap();
    let snapshot = support::sample_snapshot("digest");
    writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
    let expected = support::content_snapshot(std::path::Path::new(&store.path));
    let scope = SessionPreparationScope::enter(None, |conn| {
        assert!(conn.is_autocommit());
        conn.execute_batch("update sessions set content_hash='changed'; update messages set content_plain='stale';").unwrap();
    });
    writer::apply_session_batch(&store.conn, vec![snapshot]).unwrap();
    assert_eq!(scope.fallbacks(), 1);
    assert_eq!(
        expected,
        support::content_snapshot(std::path::Path::new(&store.path))
    );
}

#[test]
fn unknown_context_uses_the_in_lock_path() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{WriteBudget, WriteBudgetScope},
        writer::{self, SessionPreparationScope},
    };
    let temp = support::TempDir::new("unknown_context");
    let mut outputs = Vec::new();
    for limit in [Some(0), None] {
        let store = Store::open(
            &temp.path().join(format!("{limit:?}.sqlite")),
            OwnerMode::Standalone,
        )
        .unwrap();
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let input: Vec<_> = ["a", "b"].map(support::sample_snapshot).into();
        let scope = SessionPreparationScope::enter(limit, |conn| {
            let count: i64 = conn
                .query_row("select count(*) from usage_path_contexts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                count, 1,
                "planning must leave only the schema's unassigned context"
            );
        });
        writer::apply_session_batch(&store.conn, input).unwrap();
        assert_eq!(scope.fallbacks(), 0);
        let contexts: i64 = store
            .conn
            .query_row("select count(*) from usage_path_contexts", [], |r| r.get(0))
            .unwrap();
        let aliases: i64 = store
            .conn
            .query_row("select count(*) from usage_path_context_aliases", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!((contexts, aliases), (2, 1));
        outputs.push(support::content_snapshot(std::path::Path::new(&store.path)));
    }
    assert_eq!(outputs[0], outputs[1]);
}

#[test]
fn prepare_budget_falls_back_beyond_64_mib() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{WriteBudget, WriteBudgetScope},
        writer::{self, SessionPreparationScope},
    };
    let temp = support::TempDir::new("prepare_cap");
    let mut outputs = Vec::new();
    for limit in [Some(0), Some(400 * 1024), None] {
        let store = Store::open(
            &temp.path().join(format!("{limit:?}.sqlite")),
            OwnerMode::Standalone,
        )
        .unwrap();
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let mut input: Vec<_> = ["a", "b", "c"].map(support::sample_snapshot).into();
        for s in &mut input {
            s.messages[0].content_plain = "x".repeat(300 * 1024);
        }
        writer::apply_session_batch(&store.conn, input.clone()).unwrap();
        let _scope = SessionPreparationScope::enter(limit, |_| {});
        let holds = WriteHoldScope::start();
        writer::apply_session_batch(&store.conn, input).unwrap();
        assert_eq!(
            holds.report().transactions,
            if limit.is_none() { 1 } else { 3 }
        );
        outputs.push(support::content_snapshot(std::path::Path::new(&store.path)));
    }
    assert!(outputs.windows(2).all(|pair| pair[0] == pair[1]));
}

#[test]
fn identity_merges_stay_isolated_when_unchanged() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{WriteBudget, WriteBudgetScope},
        writer,
    };
    let temp = support::TempDir::new("unchanged_merge");
    let store = Store::open(&temp.path().join("test.sqlite"), OwnerMode::Standalone).unwrap();
    let _budget = WriteBudgetScope::enter(WriteBudget {
        gap: Duration::ZERO,
        ..WriteBudget::default()
    });
    let input: Vec<_> = ["a", "b", "c"].map(support::sample_snapshot).into();
    writer::apply_session_batch(&store.conn, input.clone()).unwrap();
    store.conn.execute("insert into sessions(id,session_id,harness,source_type,source_file_path,display_path,platform_path,scan_status,source_state,parse_status,created_at_utc,updated_at_utc,last_scanned_utc) values('source-status:c:/synthetic/b.jsonl',null,'codex','windows','C:/synthetic/b.jsonl','C:/synthetic/b.jsonl','C:/synthetic/b.jsonl','available','active','available','now','now','now')",[]).unwrap();
    let scope = WriteHoldScope::start();
    writer::apply_session_batch(&store.conn, input).unwrap();
    assert_eq!(scope.report().transactions, 3);
    assert_eq!(
        store
            .conn
            .query_row("select count(*) from sessions", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        3
    );
}

#[test]
fn unchanged_large_sessions_share_a_transaction() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{WriteBudget, WriteBudgetScope},
        writer,
    };
    let temp = support::TempDir::new("unchanged_large");
    let store = Store::open(&temp.path().join("test.sqlite"), OwnerMode::Standalone).unwrap();
    let _budget = WriteBudgetScope::enter(WriteBudget {
        gap: Duration::ZERO,
        ..WriteBudget::default()
    });
    let mut input: Vec<_> = ["a", "b", "c", "d"].map(support::sample_snapshot).into();
    input[0].messages = (0..300)
        .map(|index| {
            let mut m = input[1].messages[0].clone();
            m.index = index;
            m
        })
        .collect();
    input[2].tool_calls = (0..400)
        .map(|index| {
            let mut t = input[1].tool_calls[0].clone();
            t.tool_index = index;
            t
        })
        .collect();
    let first = WriteHoldScope::start();
    writer::apply_session_batch(&store.conn, input.clone()).unwrap();
    assert_eq!(first.report().transactions, 4);
    let second = WriteHoldScope::start();
    writer::apply_session_batch(&store.conn, input).unwrap();
    assert_eq!(
        second.report().transactions,
        1,
        "unchanged large sessions must share the transaction"
    );
}

#[test]
fn unchanged_admission_respects_predicted_cost_and_write_bytes() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{UnitCost, WriteBudget, WriteBudgetScope, write_admitted},
        write_lease::WriteLease,
        writer,
    };
    let temp = support::TempDir::new("unchanged_bytes");
    let mut results = Vec::new();
    for soft in [Duration::ZERO, WriteBudget::default().soft] {
        let store = Store::open(
            &temp.path().join(format!("{}.sqlite", soft.as_millis())),
            OwnerMode::Standalone,
        )
        .unwrap();
        store
            .conn
            .execute("insert into collector_hub_state(id,enabled,hub_url,machine_id) values(1,1,'http://127.0.0.1:1','fixture')", [])
            .unwrap();
        let _budget = WriteBudgetScope::enter(WriteBudget {
            soft,
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let mut input: Vec<_> = ["a", "b", "c", "d"].map(support::sample_snapshot).into();
        // Retain large message bodies while unchanged sessions queue references.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for s in &mut input[..3] {
            s.messages[0].content_plain = (0..3 * 1024 * 1024)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    alphabet[(state % 64) as usize] as char
                })
                .collect();
        }
        input[3].tool_calls = (0..15000)
            .map(|index| {
                let mut t = input[3].tool_calls[0].clone();
                t.tool_index = index;
                t
            })
            .collect();
        writer::apply_session_batch(&store.conn, input.clone()).unwrap();
        // A changed 3 MiB session is already isolated by the session-size rule.
        // Exercise the shared admission byte cap with real 3 MiB fixture rows;
        // a generous nonzero time budget makes the byte cap decide the split.
        store
            .conn
            .execute_batch("create table admission_payloads(id integer primary key, content text)")
            .unwrap();
        let lease = WriteLease::acquire(&store.conn).unwrap();
        let scope = WriteHoldScope::start();
        write_admitted(
            &store.conn,
            "reference_queue_byte_cap",
            WriteBudget {
                soft: if soft.is_zero() {
                    soft
                } else {
                    Duration::from_secs(3600)
                },
                gap: Duration::ZERO,
                ..WriteBudget::default()
            },
            input[..3].iter().enumerate(),
            |(_, snapshot)| UnitCost::Small {
                bytes: snapshot.messages[0].content_plain.len() as u64,
            },
            |(index, snapshot)| {
                store.conn.execute(
                    "insert into admission_payloads values (?,?)",
                    rusqlite::params![index as i64, snapshot.messages[0].content_plain],
                )?;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            scope.report().transactions,
            if soft.is_zero() { 3 } else { 2 },
            "two 3 MiB row writes join below 8 MiB; the third exceeds the byte cap"
        );
        let payloads: Vec<String> = store
            .conn
            .prepare("select content from admission_payloads order by id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            payloads,
            input[..3]
                .iter()
                .map(|snapshot| snapshot.messages[0].content_plain.clone())
                .collect::<Vec<_>>()
        );
        drop(lease);
        // As after hub resync, unchanged sessions must queue references again.
        store
            .conn
            .execute_batch(
                "delete from collector_hub_record_state; delete from collector_upload_outbox",
            )
            .unwrap();
        let scope = WriteHoldScope::start();
        writer::apply_session_batch(&store.conn, input[..3].to_vec()).unwrap();
        assert_eq!(
            scope.report().transactions,
            if soft.is_zero() { 3 } else { 1 },
            "unchanged large messages queue only small references and join one transaction"
        );
        let references: Vec<(String, String)> = store
            .conn
            .prepare(
                "select record_key,record_json from collector_upload_outbox order by record_key",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            references,
            ["a", "b", "c"].map(|id| (
                format!("session:session:{id}"),
                codex_sessions_collector::hub_client::SESSION_REF.to_owned()
            ))
        );
        // Already queued references stay small; predicted costly work isolates.
        let scope = WriteHoldScope::start();
        writer::apply_session_batch(&store.conn, input).unwrap();
        assert_eq!(
            scope.report().transactions,
            if soft.is_zero() { 4 } else { 2 },
            "queued references join; the predicted costly unit isolates"
        );
        results.push(support::content_snapshot(std::path::Path::new(&store.path)));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn digest_bytes_are_unchanged() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{OwnerMode, Store, writer};
    let temp = support::TempDir::new("digest_golden");
    let store = Store::open(&temp.path().join("test.sqlite"), OwnerMode::Standalone).unwrap();
    let snapshot = support::sample_snapshot("digest-golden");
    writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
    // The first write has an unknown context. The second exercises the
    // partial message/tool hasher completed with read-only planned usage ids.
    writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
    let digest: String = store
        .conn
        .query_row("select content_hash from sessions", [], |row| row.get(0))
        .unwrap();
    // CXV-214 adds two message token columns to the hashed row stream.
    assert_eq!(
        digest,
        "73979d7f95ed5faae937ce9aaa6f9c6f1fcc168d1edd34c86a6f43dc849b22be"
    );
    // Pin the derived total so changing a bucket changes only that column.
    let mut snapshot = snapshot;
    snapshot.messages[0].usage.total_tokens = Some(0);
    writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
    let baseline_digest: String = store
        .conn
        .query_row("select content_hash from sessions", [], |row| row.get(0))
        .unwrap();
    let original = support::content_snapshot(std::path::Path::new(&store.path));
    for column in ["token_cache_write", "token_reasoning"] {
        // Restore the same baseline so each new bucket changes independently.
        writer::apply_session_batch(&store.conn, vec![snapshot.clone()]).unwrap();
        let mut changed = snapshot.clone();
        if column == "token_cache_write" {
            changed.messages[0].usage.cache_write_input_tokens = Some(17);
        } else {
            changed.messages[0].usage.reasoning_output_tokens = Some(17);
        }
        writer::apply_session_batch(&store.conn, vec![changed]).unwrap();
        let changed_digest: String = store
            .conn
            .query_row("select content_hash from sessions", [], |row| row.get(0))
            .unwrap();
        assert_ne!(
            baseline_digest, changed_digest,
            "{column} must affect the digest"
        );
        let mut expected = original.clone();
        expected["sessions"][0]["content_hash"] = changed_digest.into();
        expected["messages"][0][column] = 17.into();
        support::assert_same(
            &expected,
            &support::content_snapshot(std::path::Path::new(&store.path)),
        );
    }
}

fn admission_chunks(
    costs: Vec<codex_sessions_collector::store::write_budget::UnitCost>,
    sleeps: &[Duration],
    soft: Duration,
) -> Vec<usize> {
    use codex_sessions_collector::store::{
        write_budget::{WriteBudget, WriteChunkScope, write_admitted},
        write_lease::WriteLease,
    };
    use std::{cell::RefCell, rc::Rc};
    let conn = Rc::new(padded_status_store(1));
    conn.execute_batch("create table admission_units(unit integer primary key)")
        .unwrap();
    let observed = Rc::new(RefCell::new(Vec::new()));
    let chunks = observed.clone();
    let observer_conn = conn.clone();
    let mut previous = 0usize;
    let _observer = WriteChunkScope::observe(move |phase| {
        if phase == "admission_test" {
            let count: usize = observer_conn
                .query_row("select count(*) from admission_units", [], |row| {
                    row.get::<_, i64>(0).map(|n| n as usize)
                })
                .unwrap();
            chunks.borrow_mut().push(count - previous);
            previous = count;
        }
    });
    let _lease = WriteLease::acquire(&conn).unwrap();
    write_admitted(
        &conn,
        "admission_test",
        WriteBudget {
            soft,
            gap: Duration::ZERO,
            ..WriteBudget::default()
        },
        costs.into_iter().enumerate(),
        |(_, cost)| *cost,
        |(index, _)| {
            conn.execute("insert into admission_units values (?)", [index as i64])?;
            std::thread::sleep(sleeps.get(index).copied().unwrap_or_default());
            Ok(())
        },
    )
    .unwrap();
    observed.borrow().clone()
}

#[test]
fn admission_composition_follows_class_count_and_byte_caps() {
    let _serial = budget_test();
    use codex_sessions_collector::store::write_budget::UnitCost::{Isolated, Small};
    let small = Small { bytes: 1024 };
    let big = Small {
        bytes: 5 * 1024 * 1024,
    };
    let mut input = vec![small, small, small, Isolated, small, small, Isolated];
    input.extend(std::iter::repeat_n(small, 40));
    input.extend([big, big, big]);
    assert_eq!(
        admission_chunks(input, &[], Duration::from_secs(3600)),
        [3, 1, 2, 1, 32, 9, 1, 1]
    );
    assert_eq!(
        admission_chunks(vec![Isolated, small, small], &[], Duration::from_secs(3600)),
        [1, 2]
    );
    assert!(admission_chunks(vec![], &[], Duration::from_secs(3600)).is_empty());
}

#[test]
fn admission_stops_at_half_soft_and_falls_back_after_a_slow_small_unit() {
    let _serial = budget_test();
    use codex_sessions_collector::store::write_budget::UnitCost::Small;
    let small = Small { bytes: 1 };
    let soft = Duration::from_millis(400);
    let half_soft_chunks = admission_chunks(vec![small; 6], &[Duration::from_millis(120); 6], soft);
    assert_eq!(half_soft_chunks.iter().sum::<usize>(), 6);
    // Two completed units cost at least 240 ms, beyond half-soft (200 ms).
    // Oversleep may close a chunk after one unit, but can never admit a third.
    assert!(half_soft_chunks.iter().all(|count| (1..=2).contains(count)));
    let slow_chunks = admission_chunks(
        vec![small; 8],
        &[Duration::ZERO, Duration::ZERO, Duration::from_millis(450)],
        soft,
    );
    assert_eq!(slow_chunks.iter().sum::<usize>(), 8);
    let mut written = 0;
    let slow_chunk = slow_chunks
        .iter()
        .position(|count| {
            written += count;
            written >= 3
        })
        .unwrap();
    assert_eq!(written, 3, "the slow unit must end its transaction");
    // Fallback requires a slow *multi-unit* transaction. If scheduling already
    // isolated the slow unit, a later multi-unit transaction remains valid.
    if slow_chunks[slow_chunk] > 1 {
        assert!(
            slow_chunks[slow_chunk + 1..]
                .iter()
                .all(|count| *count == 1)
        );
    }
    eprintln!("half-soft chunks={half_soft_chunks:?}; slow chunks={slow_chunks:?}");
    // Fallback belongs to one call, not to the worker thread.
    assert_eq!(admission_chunks(vec![small; 3], &[], Duration::MAX), [3]);
}

#[test]
fn soft_zero_isolates_every_unit() {
    let _serial = budget_test();
    use codex_sessions_collector::store::write_budget::UnitCost::{Isolated, Small};
    assert_eq!(
        admission_chunks(
            vec![
                Small { bytes: 1 },
                Small { bytes: 1 },
                Isolated,
                Small { bytes: 2 }
            ],
            &[],
            Duration::ZERO
        ),
        [1, 1, 1, 1]
    );
}

#[test]
fn admission_failures_preserve_the_first_error_and_transaction_semantics() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        write_budget::{UnitCost, WriteBudget, in_write_transaction, write_admitted},
        write_lease::WriteLease,
    };
    // (failing unit, SQLite auto-rollback, outer hub transaction, prefix commit fails)
    for (fail_at, auto_rollback, nested, commit_failure) in [
        (2, false, false, false),
        (0, false, false, false),
        (2, true, false, false),
        (2, false, true, false),
        (2, true, true, false),
        (2, false, false, true),
    ] {
        let conn = padded_status_store(1);
        conn.execute_batch("pragma foreign_keys=on; create table parent(id integer primary key);
            create table admission_units(unit integer primary key, parent integer references parent(id) deferrable initially deferred)")
            .unwrap();
        let _lease = WriteLease::acquire(&conn).unwrap();
        let scope = WriteHoldScope::start();
        let mut called = Vec::new();
        let mut write = || {
            write_admitted(
                &conn,
                "admission_failure",
                WriteBudget {
                    gap: Duration::ZERO,
                    ..WriteBudget::default()
                },
                0..4,
                |_| UnitCost::Small { bytes: 1 },
                |unit| {
                    called.push(unit);
                    conn.execute(
                        "insert into admission_units values (?, ?)",
                        rusqlite::params![unit as i64, commit_failure.then_some(99)],
                    )?;
                    if unit == fail_at {
                        if auto_rollback {
                            conn.execute_batch("rollback")?;
                        }
                        return Err(StoreError::Refused("unit failure witness".into()));
                    }
                    Ok(())
                },
            )
        };
        let result = if nested {
            in_write_transaction(&conn, &mut write)
        } else {
            write()
        };
        assert!(
            matches!(result, Err(StoreError::Refused(ref message)) if message == "unit failure witness")
        );
        assert_eq!(called, (0..=fail_at).collect::<Vec<_>>());
        let rows = conn
            .prepare("select unit from admission_units order by unit")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0).map(|n| n as usize))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            if !nested && !auto_rollback && !commit_failure {
                (0..fail_at).collect()
            } else {
                vec![]
            }
        );
        assert!(conn.is_autocommit());
        assert_eq!(
            scope.report().transactions,
            1,
            "one physical hold, even after rollback or failed commit"
        );
    }
}

#[test]
fn admission_savepoint_release_failure_never_reports_success() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        write_budget::{UnitCost, WriteBudget, write_admitted},
        write_lease::WriteLease,
    };
    let conn = padded_status_store(1);
    let _lease = WriteLease::acquire(&conn).unwrap();
    let scope = WriteHoldScope::start();
    let mut called = Vec::new();
    let result = write_admitted(
        &conn,
        "admission_failure",
        WriteBudget {
            soft: Duration::MAX,
            gap: Duration::ZERO,
            ..WriteBudget::default()
        },
        0..2,
        |_| UnitCost::Small { bytes: 0 },
        |unit| {
            called.push(unit);
            if unit == 0 {
                conn.execute_batch("rollback")?;
            }
            Ok(())
        },
    );
    assert!(
        matches!(result, Err(StoreError::Sql(rusqlite::Error::SqliteFailure(_, Some(ref message))))
            if message == "no such savepoint: admitted_unit"),
        "the per-unit RELEASE must detect the lost savepoint: {result:?}"
    );
    assert_eq!(
        called,
        [0],
        "RELEASE failure must stop before the next unit"
    );
    assert!(conn.is_autocommit());
    assert_eq!(scope.report().transactions, 1);
}

#[test]
fn session_admission_isolates_large_and_merging_sessions() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{WriteBudget, WriteBudgetScope, WriteChunkScope},
        writer,
    };
    use std::{cell::RefCell, rc::Rc};
    assert!(
        std::env::var_os("CODEX_SESSIONS_COLLECTOR_TIMINGS").is_none(),
        "exercise classification without diagnostic timing"
    );
    for large_content in [false, true] {
        let temp = support::TempDir::new("session_admission_classes");
        let mut outputs = Vec::new();
        for soft in [Duration::ZERO, WriteBudget::default().soft] {
            let path = temp.path().join(format!("{}.sqlite", soft.as_millis()));
            let store = Store::open(&path, OwnerMode::Standalone).unwrap();
            store.conn.execute("insert into sessions(id,session_id,harness,source_type,source_file_path,display_path,platform_path,scan_status,source_state,parse_status,created_at_utc,updated_at_utc,last_scanned_utc)
                values('source-status:c:/synthetic/d-merge.jsonl',null,'codex','windows','C:/synthetic/d-merge.jsonl','C:/synthetic/d-merge.jsonl','C:/synthetic/d-merge.jsonl','available','active','available','now','now','now')", []).unwrap();
            let _budget = WriteBudgetScope::enter(WriteBudget {
                soft,
                gap: Duration::ZERO,
                ..WriteBudget::default()
            });
            let input = ["a", "b", "c-large", "d-merge", "e"].map(|id| {
                let mut snapshot = support::sample_snapshot(id);
                if id == "c-large" {
                    if large_content {
                        snapshot.messages[0].content_plain = "x".repeat(256 * 1024 + 1);
                    } else {
                        snapshot.messages = (0..300)
                            .map(|index| {
                                let mut message = snapshot.messages[0].clone();
                                message.index = index;
                                message
                            })
                            .collect();
                    }
                }
                snapshot
            });
            let chunk_sizes = Rc::new(RefCell::new(Vec::new()));
            let chunks = chunk_sizes.clone();
            codex_sessions_collector::store::connection::ensure().unwrap();
            let view = Connection::open(&path).unwrap();
            let mut previous = 0usize;
            let observer = WriteChunkScope::observe(move |phase| {
                if phase == "sessions" {
                    let count: usize = view
                        .query_row(
                            "select count(*) from sessions where id like 'session:%'",
                            [],
                            |row| row.get::<_, i64>(0).map(|n| n as usize),
                        )
                        .unwrap();
                    chunks.borrow_mut().push(count - previous);
                    previous = count;
                }
            });
            writer::apply_session_batch(&store.conn, input.to_vec()).unwrap();
            drop(observer);
            assert_eq!(
                *chunk_sizes.borrow(),
                if soft.is_zero() {
                    vec![1; 5]
                } else {
                    vec![2, 1, 1, 1]
                }
            );
            drop(store);
            outputs.push(support::content_snapshot(&path));
        }
        assert_eq!(outputs[0], outputs[1]);
    }
}

/// Count actual SQLite VM instructions only while a physical transaction is
/// open. Stop a quadratic regression promptly rather than hanging the suite.
fn locked_steps(conn: &mut Connection) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    // The hook is attached to this live connection and removed before it drops.
    let handle = unsafe { conn.handle() } as usize;
    conn.progress_handler(
        1,
        Some(move || {
            if unsafe { rusqlite::ffi::sqlite3_get_autocommit(handle as *mut _) } == 0 {
                count.fetch_add(1, Ordering::Relaxed) > 2_000_000
            } else {
                false
            }
        }),
    )
    .unwrap();
    steps
}

fn padded_status_store(rows: usize) -> Connection {
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    schema::prepare_standalone(&mut conn, ":memory:").unwrap();
    conn.execute(
        "with recursive n(x) as (values(1) union all select x+1 from n where x < ?1)
        insert into sessions(id,harness,source_type,source_file_path,display_path,platform_path,
            scan_status,source_state,parse_status,created_at_utc,updated_at_utc,last_scanned_utc)
        select 'padding:'||x,'codex','windows','compressed-'||x||'.jsonl.zst',
            'compressed-'||x||'.jsonl.zst','compressed-'||x||'.jsonl.zst',
            'unsupported_format','active','available','now','now','now' from n",
        [rows as i64],
    )
    .unwrap();
    conn
}

fn unsupported_status(path: &str) -> codex_sessions_collector::contract::SourceStatus {
    serde_json::from_value(serde_json::json!({"harness":"codex","path":path,
        "status":"unsupported_format","state":"active"}))
    .unwrap()
}

#[test]
fn status_membership_total_work_scales_with_applied_sources() {
    let _serial = budget_test();
    use codex_sessions_collector::store::writer;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let mut measured = Vec::new();
    for rows in [1_000, 70_553] {
        let mut conn = padded_status_store(rows);
        let steps = Arc::new(AtomicU64::new(0));
        let counted = steps.clone();
        conn.progress_handler(
            100,
            Some(move || {
                counted.fetch_add(100, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        let mut status = unsupported_status("compressed-1.jsonl.zst");
        status.state = "codex_archived".into();
        writer::apply_source_statuses(&conn, &[status]).unwrap();
        conn.progress_handler(0, None::<fn() -> bool>).unwrap();
        measured.push(steps.load(Ordering::Relaxed));
        let state: String = conn
            .query_row(
                "select source_state from sessions where id='padding:1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "codex_archived");
    }
    assert!(
        measured[1] < measured[0] * 3,
        "total membership VM steps: {measured:?}"
    );
}
#[test]
fn status_lock_work_scales_with_changes_and_70k_unchanged_rows_do_not_write() {
    let _serial = budget_test();
    use codex_sessions_collector::store::writer;
    use std::sync::atomic::Ordering;
    let mut measured = Vec::new();
    for rows in [1_000, 70_553] {
        let mut conn = padded_status_store(rows);
        let mut changed = unsupported_status("compressed-1.jsonl.zst");
        changed.state = "codex_archived".into();
        let steps = locked_steps(&mut conn);
        writer::apply_source_statuses(&conn, &[changed]).unwrap();
        measured.push(steps.load(Ordering::Relaxed));
        conn.progress_handler(0, None::<fn() -> bool>).unwrap();
        let statuses: Vec<_> = (2..=rows)
            .map(|n| unsupported_status(&format!("compressed-{n}.jsonl.zst")))
            .collect();
        let scope = WriteHoldScope::for_phase("statuses");
        let steps = locked_steps(&mut conn);
        writer::apply_source_statuses(&conn, &statuses).unwrap();
        conn.progress_handler(0, None::<fn() -> bool>).unwrap();
        assert_eq!(
            scope.report().transactions,
            0,
            "unchanged error statuses must not acquire a write lock"
        );
        assert_eq!(steps.load(Ordering::Relaxed), 0);
    }
    assert!(
        measured[1] * 2 < measured[0] * 3,
        "in-lock VM steps: {measured:?}"
    );
}

#[test]
fn status_full_input_t2_stays_below_reviewed_bound() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        write_budget::{WriteBudget, WriteBudgetScope, WriteChunkScope},
        writer,
    };
    use std::{cell::Cell, rc::Rc, sync::atomic::Ordering};
    let _budget = WriteBudgetScope::enter(WriteBudget {
        soft: Duration::ZERO,
        gap: Duration::ZERO,
        ..WriteBudget::default()
    });
    let mut measurements = Vec::new();
    for count in [1000, 70553] {
        let temp = support::TempDir::new("status_t2");
        let path = temp.path().join("db.sqlite");
        let conn = padded_status_store(count);
        conn.execute("vacuum into ?", [path.to_str().unwrap()])
            .unwrap();
        drop(conn);
        codex_sessions_collector::store::connection::ensure().unwrap();
        let mut conn = Connection::open(&path).unwrap();
        codex_sessions_collector::store::connection::ensure().unwrap();
        let viewer = Connection::open(&path).unwrap();
        let injected = Rc::new(Cell::new(false));
        let did = injected.clone();
        let observer = WriteChunkScope::observe(move |p| {
            if p == "statuses" && !did.replace(true) {
                viewer
                    .execute("update sessions set is_pinned=1 where id='padding:1'", [])
                    .unwrap();
            }
        });
        let input: Vec<_> = (1..=count)
            .map(|n| {
                let mut s = unsupported_status(&format!("compressed-{n}.jsonl.zst"));
                if n <= 2 {
                    s.state = "codex_archived".into();
                }
                s
            })
            .collect();
        let steps = locked_steps(&mut conn);
        let holds = WriteHoldScope::for_phase("statuses");
        writer::apply_source_statuses(&conn, &input).unwrap();
        drop(observer);
        conn.progress_handler(0, None::<fn() -> bool>).unwrap();
        let steps = steps.load(Ordering::Relaxed);
        let transactions = holds.report().transactions;
        assert!(injected.get());
        assert!(steps <= 2967, "steps={steps}");
        assert!(transactions <= 4);
        assert_eq!(
            conn.query_row(
                "select count(*) from sessions where source_state='codex_archived'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        eprintln!(
            "T2 rows={count} inputs={} in_lock_steps={steps} transactions={transactions} max_hold_ms={:.3}",
            input.len(),
            holds.report().max_ms
        );
        measurements.push((steps, transactions));
    }
    assert_eq!(measurements[0], measurements[1]);
}

#[test]
fn compressed_noop_preserves_placeholder_metadata_journal_and_hub_queue() {
    let _serial = budget_test();
    use codex_sessions_collector::{
        codex::{
            self,
            parser::{ParserOptions, SourceType},
            scanner::{ScanOptions, session_scan_roots},
        },
        path_mapping::PathMapper,
        store::{OwnerMode, Store},
    };
    let temp = support::TempDir::new("compressed_metadata");
    let home = support::codex_home(&temp, &[]);
    let path = support::day_folder(&home).join("unsupported.jsonl.gz");
    std::fs::write(&path, b"compressed").unwrap();
    let store = Store::open(&temp.path().join("fixture.sqlite"), OwnerMode::Standalone).unwrap();
    let options = ScanOptions {
        roots: session_scan_roots(home.to_str().unwrap(), SourceType::Windows),
        mapper: PathMapper::new(String::new()),
        parser: ParserOptions::default(),
        parser_workers: 1,
        wsl_root_retry_delays: vec![],
        thread_names: Default::default(),
        force: false,
    };
    codex::collect(&store, &options, false).unwrap();
    let metadata: (i64, Option<String>) = store
        .conn
        .query_row(
            "select file_size,modified_utc from sessions where scan_status='unsupported_format'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        metadata,
        (0, None),
        "unsupported placeholders retain legacy metadata"
    );
    store.conn.execute("insert into collector_hub_state(id,enabled,hub_url,machine_id) values (1,1,'http://127.0.0.1:1','fixture')",[]).unwrap();
    let tables = [
        "sessions",
        "session_changes",
        "session_change_state",
        "collector_upload_outbox",
        "collector_hub_record_state",
    ];
    let before: Vec<_> = tables
        .iter()
        .map(|table| support::rows(&store.conn, &format!("select * from {table}")))
        .collect();
    // Extension-based status is unchanged even when the compressed file's
    // content revision changes. No persisted revision is needed to know that.
    std::fs::write(&path, b"a different compressed revision").unwrap();
    let holds = WriteHoldScope::start();
    codex::collect(&store, &options, false).unwrap();
    assert_eq!(holds.report().transactions, 0);
    let after: Vec<_> = tables
        .iter()
        .map(|table| support::rows(&store.conn, &format!("select * from {table}")))
        .collect();
    assert_eq!(before, after);
}

#[test]
fn steady_state_full_scan_with_compressed_sources_has_zero_write_transactions() {
    let _serial = budget_test();
    use codex_sessions_collector::{
        codex::{
            self,
            parser::{ParserOptions, SourceType},
            scanner::{ScanOptions, session_scan_roots},
        },
        path_mapping::PathMapper,
        store::{OwnerMode, Store},
    };
    let temp = support::TempDir::new("steady_compressed");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    std::fs::write(
        support::day_folder(&home).join("unsupported.jsonl.gz"),
        b"compressed",
    )
    .unwrap();
    let store = Store::open(&temp.path().join("fixture.sqlite"), OwnerMode::Standalone).unwrap();
    let options = ScanOptions {
        roots: session_scan_roots(home.to_str().unwrap(), SourceType::Windows),
        mapper: PathMapper::new(String::new()),
        parser: ParserOptions::default(),
        parser_workers: 1,
        wsl_root_retry_delays: vec![],
        thread_names: Default::default(),
        force: false,
    };
    codex::collect(&store, &options, false).unwrap();
    let holds = WriteHoldScope::start();
    let report = codex::collect(&store, &options, false).unwrap();
    assert_eq!(report.counts.files_parsed, 0);
    assert_eq!(
        holds.report().transactions,
        0,
        "unchanged scan must not churn data_version: {:?}",
        holds.report()
    );
}

#[test]
fn one_session_lock_work_is_independent_of_cached_table_size() {
    let _serial = budget_test();
    use codex_sessions_collector::store::writer;
    use std::sync::atomic::Ordering;
    let mut measured = Vec::new();
    for rows in [1_000, 50_000] {
        let mut conn = padded_status_store(rows);
        let steps = locked_steps(&mut conn);
        writer::apply_session_batch(&conn, vec![support::sample_snapshot("changed")]).unwrap();
        measured.push(steps.load(Ordering::Relaxed));
        conn.progress_handler(0, None::<fn() -> bool>).unwrap();
    }
    eprintln!("session in-lock VM steps: {measured:?}");
    assert!(
        measured[1] * 2 < measured[0] * 3,
        "in-lock VM steps: {measured:?}"
    );
}

#[test]
fn chunking_preserves_complete_table_contents_at_session_boundaries() {
    let _serial = budget_test();
    use codex_sessions_collector::{
        codex::{
            self,
            parser::{ParserOptions, SourceType},
            scanner::{ScanOptions, session_scan_roots},
        },
        contract::{Envelope, ProjectHint, ProjectHints, Record, SessionRef, ThreadName},
        path_mapping::PathMapper,
        store::{
            OwnerMode, Store,
            write_budget::{WriteBudget, WriteBudgetScope},
        },
    };
    let temp = support::TempDir::new("chunk_equivalence");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    std::fs::write(
        support::day_folder(&home).join("unsupported.jsonl.gz"),
        b"compressed",
    )
    .unwrap();
    let mut outputs = Vec::new();
    for soft in [Duration::ZERO, WriteBudget::default().soft] {
        let db = temp.path().join(format!("{}.sqlite", soft.as_millis()));
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let _budget = WriteBudgetScope::enter(WriteBudget {
            soft,
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let snapshots: Vec<_> = (0..4)
            .map(|n| support::sample_snapshot(&format!("chunk-{n}")))
            .collect();
        let sessions = WriteHoldScope::for_phase("sessions");
        store
            .apply(
                snapshots
                    .iter()
                    .cloned()
                    .map(|snapshot| Envelope::new(Record::SessionSnapshot(Box::new(snapshot))))
                    .collect(),
            )
            .unwrap();
        assert_eq!(
            sessions.report().transactions,
            if soft.is_zero() { 4 } else { 1 },
            "small sessions share a transaction; soft=0 isolates each"
        );
        let mut records: Vec<_> = snapshots
            .iter()
            .map(|snapshot| {
                Envelope::new(Record::ThreadName(ThreadName {
                    harness: "codex".into(),
                    session_id: snapshot.session.session_id.clone().unwrap(),
                    thread_name: "display name".into(),
                }))
            })
            .collect();
        records.extend((0..3).map(|n| {
            Envelope::new(Record::SourceStatus(unsupported_status(&format!(
                "unsupported-{n}.jsonl.zst"
            ))))
        }));
        records.push(Envelope::new(Record::ProjectHints(ProjectHints {
            harness: "codex".into(),
            sessions: snapshots
                .iter()
                .map(|snapshot| SessionRef {
                    session_id: snapshot.session.session_id.clone(),
                    source_path: snapshot.source.path.clone(),
                })
                .collect(),
            hints: vec![ProjectHint {
                working_directory: "C:\\nonexistent\\synthetic".into(),
                project_name: "Refined".into(),
            }],
        })));
        let statuses = WriteHoldScope::for_phase("statuses");
        store.apply(records).unwrap();
        assert_eq!(
            statuses.report().transactions,
            if soft.is_zero() { 3 } else { 1 }
        );
        // Exercise the real scanner as well as contract writers on identical
        // roots; generated IDs and timestamps are normalized by the shared
        // natural-content snapshot, including FTS and usage projections.
        codex::collect(
            &store,
            &ScanOptions {
                roots: session_scan_roots(home.to_str().unwrap(), SourceType::Windows),
                mapper: PathMapper::new(String::new()),
                parser: ParserOptions::default(),
                parser_workers: 1,
                wsl_root_retry_delays: vec![],
                thread_names: Default::default(),
                force: false,
            },
            false,
        )
        .unwrap();
        drop(store);
        outputs.push(support::content_snapshot(&db));
    }
    assert_eq!(outputs[0], outputs[1]);
}

#[test]
fn chunk_gap_admits_a_waiting_viewer_between_consecutive_transactions() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store,
        write_budget::{WriteBudget, write_chunked},
    };
    use std::sync::mpsc;
    let temp = support::TempDir::new("chunk_gap");
    let path = temp.path().join("fixture.sqlite");
    let store = Store::open(&path, OwnerMode::Standalone).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (start_tx, start_rx) = mpsc::channel();
    let probe = std::thread::spawn(move || {
        codex_sessions_collector::store::connection::ensure().unwrap();
        let conn = Connection::open(path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        ready_tx.send(()).unwrap();
        start_rx.recv().unwrap();
        let mut max = Duration::ZERO;
        let mut success = 0;
        for _ in 0..8 {
            let start = std::time::Instant::now();
            conn.execute_batch("begin immediate; rollback").unwrap();
            max = max.max(start.elapsed());
            success += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
        (success, max)
    });
    ready_rx.recv().unwrap();
    let last = std::cell::Cell::new(None);
    let mut gaps = Vec::new();
    let _lease =
        codex_sessions_collector::store::write_lease::WriteLease::acquire(&store.conn).unwrap();
    write_chunked(
        &store.conn,
        "gap_proof",
        WriteBudget {
            soft: Duration::ZERO,
            ..WriteBudget::default()
        },
        usize::MAX,
        0..4,
        || {
            if let Some(last) = last.get() {
                gaps.push(std::time::Instant::now().duration_since(last));
            }
            Ok(())
        },
        |_, index| {
            store.conn.execute(
                "insert into app_metadata values (?,'v','now')",
                [format!("gap-{index}")],
            )?;
            if index == 0 {
                start_tx.send(()).unwrap();
            }
            std::thread::sleep(Duration::from_millis(65));
            last.set(Some(std::time::Instant::now()));
            Ok(())
        },
    )
    .unwrap();
    let (success, max) = probe.join().unwrap();
    assert_eq!(success, 8);
    assert_eq!(gaps.len(), 3, "all four chunks must run independently");
    // User decision (2026-10-24, CXV-185): background-isolate viewer writes
    // may wait about 2 seconds. Product transaction/gap budgets stay unchanged.
    eprintln!("chunk gap viewer_wait_ms={:.3}", max.as_secs_f64() * 1000.0);
    assert!(max < Duration::from_millis(2500), "viewer wait {max:?}");
    assert!(
        gaps.iter().all(|gap| *gap >= Duration::from_millis(150)),
        "gaps: {gaps:?}"
    );
}

#[test]
fn rollback_journal_to_wal_has_a_measured_owner() {
    let _serial = budget_test();
    let temp = support::TempDir::new("journal_mode_hold");
    let db = temp.path().join("rollback.sqlite");
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open(&db).unwrap();
    conn.execute_batch("create table fixture(id integer)")
        .unwrap();
    assert_eq!(&std::fs::read(&db).unwrap()[18..20], &[1, 1]);
    let holds = WriteHoldScope::for_phase("journal_mode");
    schema::configure(&mut conn, 100).unwrap();
    assert!(conn.is_autocommit());
    assert_eq!(&std::fs::read(&db).unwrap()[18..20], &[2, 2]);
    assert_eq!(holds.report().transactions, 1);
    assert_eq!(holds.report().max_phase.as_deref(), Some("journal_mode"));
    assert!(holds.report().max_ms > 0.0);
}

#[cfg(debug_assertions)]
#[test]
fn completeness_open_bootstrap_and_migration() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{OwnerMode, Store, write_budget::audit::WriteAudit};
    let temp = support::TempDir::new("audit_bootstrap");
    let old = temp.path().join("old.sqlite");
    support::create_database_at_version(&old, 29);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = Connection::open(&old).unwrap();
    conn.execute_batch("update database_generations set target_schema_version=16; update database_state set active_usage_generation_id=(select min(id) from database_generations)").unwrap();
    conn.execute(
        "update app_metadata set value='collector' where key='database_owner'",
        [],
    )
    .unwrap();
    let mode: String = conn
        .query_row("pragma journal_mode=delete", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    drop(conn);
    let audit = WriteAudit::start();
    let store = Store::open(&old, OwnerMode::Standalone).unwrap();
    assert_eq!(
        schema::last_applied_version(&store.conn).unwrap(),
        schema::SUPPORTED_SCHEMA_VERSION
    );
    drop(store);
    let fresh = Store::open(&temp.path().join("new.sqlite"), OwnerMode::Standalone).unwrap();
    assert_eq!(
        schema::last_applied_version(&fresh.conn).unwrap(),
        schema::SUPPORTED_SCHEMA_VERSION
    );
    // Includes writes after Connection moved out of Store::open.
    schema::in_write_transaction(&fresh.conn, || {
        fresh.conn.execute(
            "insert into app_metadata values ('audit-move','v','now')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let report = audit.report();
    assert_eq!(report.connections, 2);
    assert!(report.commits > 0);
    audit.assert_complete();
}

#[cfg(debug_assertions)]
#[test]
fn completeness_guard_detects_unowned_commit_and_special_pragma() {
    let _serial = budget_test();
    use codex_sessions_collector::store::write_budget::audit::WriteAudit;
    let temp = support::TempDir::new("audit_negative");
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open(temp.path().join("fixture.sqlite")).unwrap();
    conn.execute_batch("create table fixture(id integer)")
        .unwrap();
    let audit = WriteAudit::start();
    audit.attach(&mut conn).unwrap();
    // Deliberate accounting mutants: the guard must catch both historical
    // defect classes without relying on the phase-specific regression tests.
    conn.execute("insert into fixture values (1)", []).unwrap();
    conn.query_row("pragma journal_mode=wal", [], |row| row.get::<_, String>(0))
        .unwrap();
    let report = audit.report();
    assert!(report.commits > 0);
    assert!(report.unattributed.iter().any(|entry| entry == "commit"));
    assert!(
        report
            .unattributed
            .iter()
            .any(|entry| entry == "pragma journal_mode")
    );
    assert!(std::panic::catch_unwind(|| report.assert_complete()).is_err());
}

#[cfg(debug_assertions)]
#[test]
fn completeness_guard_rejects_missing_completion_after_already_wal_configure() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{OwnerMode, Store, write_budget::audit::WriteAudit};
    let temp = support::TempDir::new("audit_replaced_completion");
    let mut store =
        Store::open(&temp.path().join("fixture.sqlite"), OwnerMode::Standalone).unwrap();
    let audit = WriteAudit::start();
    audit.attach(&mut store.conn).unwrap();
    let holds = WriteHoldScope::start();
    let _lease =
        codex_sessions_collector::store::write_lease::WriteLease::acquire(&store.conn).unwrap();
    schema::begin_write(&store.conn).unwrap();
    store
        .conn
        .execute(
            "insert into app_metadata values ('missing-original-completion','v','now')",
            [],
        )
        .unwrap();
    store.conn.execute_batch("commit").unwrap(); // deliberately omit finish
    drop(_lease); // Hook setup needs exclusive access after the transaction ends.
    assert_eq!(audit.report().commits, 1);
    assert_eq!(holds.report().transactions, 0);
    // This no-op WAL configuration used to replace the unfinished owner and
    // let its unrelated sample erase the original commit's pending receipt.
    schema::configure(&mut store.conn, 100).unwrap();
    assert_eq!(audit.report().commits, 1);
    assert_eq!(holds.report().transactions, 1);
    assert_eq!(holds.report().max_phase.as_deref(), Some("journal_mode"));
    assert!(
        std::panic::catch_unwind(|| audit.report().assert_complete()).is_err(),
        "the journal_mode sample must not cover the original write commit"
    );
}

#[cfg(debug_assertions)]
#[test]
fn completeness_guard_detects_missing_completion() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{OwnerMode, Store, write_budget::audit::WriteAudit};
    let temp = support::TempDir::new("audit_completion");
    let audit = WriteAudit::start();
    let store = Store::open(&temp.path().join("fixture.sqlite"), OwnerMode::Standalone).unwrap();
    let _lease =
        codex_sessions_collector::store::write_lease::WriteLease::acquire(&store.conn).unwrap();
    schema::begin_write(&store.conn).unwrap();
    store
        .conn
        .execute(
            "insert into app_metadata values ('missing-completion','v','now')",
            [],
        )
        .unwrap();
    store.conn.execute_batch("commit").unwrap(); // deliberately omit finish/record
    assert!(std::panic::catch_unwind(|| audit.report().assert_complete()).is_err());
    // Clean the deliberately incomplete owner through the production finish path.
    assert!(schema::finish(&store.conn, Ok(())).is_err());
    audit.assert_complete();
}

#[cfg(debug_assertions)]
#[test]
fn completeness_codex_claude_and_price_history() {
    let _serial = budget_test();
    use codex_sessions_collector::{
        claude::{self, ClaudeRoot, ClaudeScanOptions},
        codex::{
            self,
            parser::{ParserOptions, SourceType},
            scanner::{ScanOptions, session_scan_roots},
        },
        path_mapping::PathMapper,
        price_history,
        store::{OwnerMode, Store, write_budget::audit::WriteAudit},
    };
    let temp = support::TempDir::new("audit_scans");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let claude_root = temp.path().join("claude");
    std::fs::create_dir_all(claude_root.join("project")).unwrap();
    std::fs::write(claude_root.join("project/audit.jsonl"), serde_json::json!({
        "type":"user", "sessionId":"audit-claude", "uuid":"audit-message", "timestamp":"2026-01-01T00:00:00Z",
        "message":{"role":"user","content":"audit fixture"}
    }).to_string()+"\n").unwrap();
    let audit = WriteAudit::start();
    let store = Store::open(&temp.path().join("fixture.sqlite"), OwnerMode::Standalone).unwrap();
    let codex = codex::collect(
        &store,
        &ScanOptions {
            roots: session_scan_roots(home.to_str().unwrap(), SourceType::Windows),
            mapper: PathMapper::new(String::new()),
            parser: ParserOptions::default(),
            parser_workers: 1,
            wsl_root_retry_delays: vec![],
            thread_names: Default::default(),
            force: true,
        },
        false,
    )
    .unwrap();
    assert!(codex.applied.sessions > 0);
    audit.assert_complete();
    let before = audit.report().commits;
    let claude = claude::collect(
        &store,
        &ClaudeScanOptions {
            roots: vec![ClaudeRoot {
                path: claude_root.to_string_lossy().into_owned(),
                source_type: SourceType::Windows,
            }],
            mapper: PathMapper::new(String::new()),
            parser: Default::default(),
            workers: 1,
            force: true,
            resolve_wsl_projects: false,
        },
    )
    .unwrap();
    assert!(claude.applied.sessions > 0);
    assert!(audit.report().commits > before);
    audit.assert_complete();
    let before = audit.report().commits;
    let history = price_history::synchronize(temp.path(), "machine-a", serde_json::json!({
        "protocol":1, "observations":[{
            "origin":"machine-a", "authority":"local", "observed_at_utc":"2026-01-01T00:00:00.000000Z",
            "provider":"provider", "model_id":"provider/model", "model":{"id":"provider/model","pricing":{"prompt":"0.1"}}
        }]
    })).unwrap();
    assert_eq!(history["observations"].as_array().unwrap().len(), 1);
    assert!(audit.report().commits > before);
    audit.assert_complete();
}

#[test]
fn hold_stats_distribution_and_max_phase() {
    let _serial = budget_test();
    let mut stats = HoldStats::default();
    for ms in 1..=100 {
        stats.record(Duration::from_millis(ms), "sessions");
    }
    stats.record(Duration::from_millis(900), "statuses");
    let report = stats.report();
    assert_eq!(report.transactions, 101);
    assert_eq!(report.max_ms, 900.0);
    assert_eq!(report.p99_ms, 100.0); // nearest rank ceil(.99 * 101) = 100
    assert_eq!(report.max_phase.as_deref(), Some("statuses"));
}

#[test]
fn hold_stats_empty_and_submillisecond() {
    let _serial = budget_test();
    let mut stats = HoldStats::default();
    let report = stats.report();
    assert_eq!(report.transactions, 0);
    assert_eq!(report.max_ms, 0.0);
    assert_eq!(report.p99_ms, 0.0);
    assert_eq!(report.max_phase, None);
    stats.record(Duration::from_micros(125), "tiny");
    assert_eq!(stats.report().max_ms, 0.125);
    assert!(stats.report().p99_ms >= 0.125);
    assert!(stats.report().p99_ms <= 1.0);
}

#[test]
fn hold_stats_commit_rollback_nested_and_scope_restoration() {
    let _serial = budget_test();
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    schema::prepare_standalone(&mut conn, ":memory:").unwrap();
    let scope = WriteHoldScope::start();
    let phase = write_phase("outer");
    schema::in_write_transaction(&conn, || {
        let _inner = write_phase("nested");
        schema::begin_write(&conn)?;
        schema::finish(&conn, Ok(()))
    })
    .unwrap();
    drop(phase);
    let phase = write_phase("failed");
    let _lease = codex_sessions_collector::store::write_lease::WriteLease::acquire(&conn).unwrap();
    schema::begin_write(&conn).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(schema::finish::<()>(&conn, Err(StoreError::Refused("test".into()))).is_err());
    drop(phase);
    let stats = scope.report();
    assert_eq!(stats.transactions, 2); // savepoints do not release the write lock
    assert!(stats.max_ms >= 20.0);
    assert_eq!(stats.max_phase.as_deref(), Some("failed"));
    let next = WriteHoldScope::start();
    let _lease = codex_sessions_collector::store::write_lease::WriteLease::acquire(&conn).unwrap();
    schema::begin_write(&conn).unwrap();
    schema::finish(&conn, Ok(())).unwrap();
    assert_eq!(next.report().transactions, 1);
    assert_eq!(next.report().max_phase.as_deref(), Some("unlabelled"));
}

#[test]
fn hold_stats_refusal_and_panic_rollback_are_measured() {
    let _serial = budget_test();
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    schema::prepare_standalone(&mut conn, ":memory:").unwrap();
    let scope = WriteHoldScope::start();
    let _phase = write_phase("panic");
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = schema::in_write_transaction(&conn, || -> schema::StoreResult<()> {
            panic!("synthetic");
        });
    }));
    assert!(panic.is_err());
    assert!(conn.is_autocommit());
    conn.execute(
        "update schema_version set version = 999 where version = ?",
        [schema::SUPPORTED_SCHEMA_VERSION],
    )
    .unwrap();
    let _lease = codex_sessions_collector::store::write_lease::WriteLease::acquire(&conn).unwrap();
    assert!(schema::begin_write(&conn).is_err());
    assert!(conn.is_autocommit());
    assert_eq!(scope.report().transactions, 2);
}

#[test]
fn hold_stats_commit_failure_records_rollback() {
    let _serial = budget_test();
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    schema::prepare_standalone(&mut conn, ":memory:").unwrap();
    // A commit hook rejection exercises the real failed-COMMIT cleanup path.
    conn.commit_hook(Some(|| true)).unwrap();
    let scope = WriteHoldScope::start();
    let _phase = write_phase("commit_failure");
    let _lease = codex_sessions_collector::store::write_lease::WriteLease::acquire(&conn).unwrap();
    schema::begin_write(&conn).unwrap();
    conn.execute(
        "insert into app_metadata values ('hold_test','v','now')",
        [],
    )
    .unwrap();
    assert!(schema::finish(&conn, Ok(())).is_err());
    assert!(conn.is_autocommit());
    assert_eq!(scope.report().transactions, 1);
    assert_eq!(scope.report().max_phase.as_deref(), Some("commit_failure"));
    assert_eq!(
        conn.query_row(
            "select count(*) from app_metadata where key='hold_test'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn hold_stats_waiting_for_begin_is_not_a_hold() {
    let _serial = budget_test();
    let temp = support::TempDir::new("hold_stats_busy");
    let db = support::viewer_database(&temp);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let blocked = Connection::open(&db).unwrap();
    blocked.busy_timeout(Duration::from_millis(30)).unwrap();
    codex_sessions_collector::store::connection::ensure().unwrap();
    let owner = Connection::open(&db).unwrap();
    owner.execute_batch("begin immediate").unwrap();
    let scope = WriteHoldScope::start();
    let _lease =
        codex_sessions_collector::store::write_lease::WriteLease::acquire(&blocked).unwrap();
    assert!(schema::begin_write(&blocked).is_err());
    assert_eq!(scope.report().transactions, 0);
    owner.execute_batch("rollback").unwrap();
    schema::begin_write(&blocked).unwrap();
    schema::finish(&blocked, Ok(())).unwrap();
    assert_eq!(scope.report().transactions, 1);
}

#[test]
fn hold_stats_scan_reports_json_and_text() {
    let _serial = budget_test();
    let temp = support::TempDir::new("hold_stats_reports");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = support::viewer_database(&temp);
    let result = support::scan(&db, &home, &["--json"]);
    assert!(result.status.success(), "{:?}", result);
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(report["write_hold"]["transactions"].as_u64().unwrap() > 0);
    assert!(report["write_hold"]["max_ms"].as_f64().unwrap() > 0.0);
    assert!(report["write_hold"]["p99_ms"].as_f64().unwrap() > 0.0);
    assert!(report["write_hold"]["max_phase"].as_str().is_some());
    let result = support::scan(&db, &home, &[]);
    assert!(result.status.success());
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("write_hold:")
    );
    let root = temp.path().join("claude");
    std::fs::create_dir(&root).unwrap();
    for json in [true, false] {
        let mut command = support::collector();
        command
            .args(["claude", "scan", "--no-wsl-projects", "--db"])
            .arg(&db)
            .arg("--claude-root")
            .arg(&root);
        if json {
            command.arg("--json");
        }
        let result = command.output().unwrap();
        assert!(result.status.success(), "{:?}", result);
        if json {
            let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            assert!(report["write_hold"]["transactions"].is_u64());
            assert!(report["write_hold"]["max_ms"].is_number());
            assert!(report["write_hold"]["p99_ms"].is_number());
            assert!(report["write_hold"].get("max_phase").is_some());
        } else {
            assert!(
                String::from_utf8(result.stdout)
                    .unwrap()
                    .contains("write_hold:")
            );
        }
    }
}

#[test]
fn autocommit_statements_are_measured_without_counting_outer_writes_twice() {
    let _serial = budget_test();
    use codex_sessions_collector::store::write_budget::execute_write;
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    schema::prepare_standalone(&mut conn, ":memory:").unwrap();
    let statements = WriteHoldScope::for_phase("single_statement");
    execute_write(
        &conn,
        "single_statement",
        "create table hold_single(id integer primary key)",
        [],
    )
    .unwrap();
    execute_write(
        &conn,
        "single_statement",
        "insert into hold_single values (?)",
        [1],
    )
    .unwrap();
    execute_write(
        &conn,
        "single_statement",
        "update hold_single set id = ?",
        [2],
    )
    .unwrap();
    execute_write(
        &conn,
        "single_statement",
        "delete from hold_single where id = ?",
        [2],
    )
    .unwrap();
    assert_eq!(statements.report().transactions, 4);
    assert_eq!(
        statements.report().max_phase.as_deref(),
        Some("single_statement")
    );
    assert!(
        execute_write(
            &conn,
            "single_statement",
            "insert into hold_single values (null),(1),(1)",
            []
        )
        .is_err()
    );
    assert!(conn.is_autocommit());
    assert_eq!(statements.report().transactions, 5);
    assert_eq!(
        conn.query_row("select count(*) from hold_single", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let outer = WriteHoldScope::for_phase("outer_statement");
    let _phase = write_phase("outer_statement");
    schema::in_write_transaction(&conn, || {
        execute_write(
            &conn,
            "single_statement",
            "insert into hold_single values (3)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(outer.report().transactions, 1);
    assert_eq!(statements.report().transactions, 5);
}

#[test]
fn hub_bootstrap_identity_and_each_ddl_statement_have_write_holds() {
    let _serial = budget_test();
    use codex_sessions_collector::{hub_annotations, hub_server::HubConfig};
    let temp = support::TempDir::new("hub_bootstrap_holds");
    let config: HubConfig = serde_json::from_value(serde_json::json!({
        "owner_token":"fixture-owner", "machines":{"machine-a":"fixture-token"}
    }))
    .unwrap();
    let identity = WriteHoldScope::for_phase("hub_identity");
    let schema = WriteHoldScope::for_phase("hub_schema");
    #[cfg(debug_assertions)]
    let audit = codex_sessions_collector::store::write_budget::audit::WriteAudit::start();
    let result = hub_annotations::read(
        temp.path(),
        &config,
        serde_json::json!({
            "protocol":1, "machine":"machine-a", "reference":"history://machine-a/absent"
        }),
    );
    assert_eq!(result.unwrap_err().0, 404);
    assert_eq!(identity.report().transactions, 1);
    assert_eq!(identity.report().max_phase.as_deref(), Some("hub_identity"));
    // The two DDL statements keep their original independent commit boundaries.
    assert_eq!(schema.report().transactions, 2);
    assert_eq!(schema.report().max_phase.as_deref(), Some("hub_schema"));
    #[cfg(debug_assertions)]
    audit.assert_complete();
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = Connection::open(temp.path().join("machine-a.sqlite")).unwrap();
    assert_eq!(
        conn.query_row(
            "select value from app_metadata where key='machine_id'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "machine-a"
    );
}

#[test]
fn reader_snapshot_makes_checkpoint_partial_without_failing_the_write() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{
        OwnerMode, Store, wal, write_budget::in_write_transaction,
    };
    let temp = support::TempDir::new("wal_reader");
    let db = temp.path().join("fixture.sqlite");
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    assert_eq!(
        wal::checkpoint(&store.conn, "idle").result,
        wal::CheckpointResult::Complete
    );
    codex_sessions_collector::store::connection::ensure().unwrap();
    let reader = Connection::open(&db).unwrap();
    reader
        .execute_batch("begin; select count(*) from app_metadata")
        .unwrap();
    let _policy = wal::WalPolicyScope::enter(wal::WalPolicy {
        threshold_frames: 64,
        ..Default::default()
    });
    let before = wal::checkpoint_report();
    in_write_transaction(&store.conn, || {
        for i in 0..100 {
            store.conn.execute(
                "insert into app_metadata values (?,?,'now')",
                rusqlite::params![format!("reader-{i}"), "x".repeat(3000)],
            )?;
        }
        Ok(())
    })
    .unwrap();
    let partial = wal::checkpoint_report();
    assert_eq!(partial.partial - before.partial, 1);
    assert_eq!(partial.failed, before.failed);
    assert!(
        partial.max_tx_frames >= 64,
        "fixture must reach checkpoint threshold"
    );
    assert_eq!(
        reader
            .query_row(
                "select count(*) from app_metadata where key like 'reader-%'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    reader.execute_batch("commit").unwrap();
    let outcome = wal::checkpoint(&store.conn, "idle");
    assert_eq!(outcome.result, wal::CheckpointResult::Complete);
    assert_eq!(outcome.log_frames, outcome.checkpointed_frames);
    assert_eq!(
        reader
            .query_row(
                "select count(*) from app_metadata where key like 'reader-%'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        100
    );
}

#[test]
fn store_drop_checkpoints_due_writes_but_skips_cancelled_and_panicking() {
    let _serial = budget_test();
    use codex_sessions_collector::store::{OwnerMode, Store, wal};
    for mode in ["normal", "cancelled", "panicking"] {
        let temp = support::TempDir::new("wal_drop");
        let db = temp.path().join("fixture.sqlite");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        codex_sessions_collector::store::connection::ensure().unwrap();
        let viewer = Connection::open(&db).unwrap();
        let _policy = wal::WalPolicyScope::enter(wal::WalPolicy {
            threshold_frames: 1,
            ..Default::default()
        });
        // A raw committed statement reaches the hook but bypasses finish_immediate,
        // so Drop is the only collector checkpoint opportunity in this fixture.
        store
            .conn
            .execute("insert into app_metadata values ('drop-due','v','now')", [])
            .unwrap();
        let before = wal::checkpoint_report();
        match mode {
            "normal" => drop(store),
            "cancelled" => {
                wal::test_hooks::with_cancelled(|| drop(store));
            }
            _ => {
                let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _store = store;
                    panic!("synthetic Drop unwind");
                }));
                assert!(panic.is_err());
            }
        }
        let after = wal::checkpoint_report();
        assert_eq!(
            after.checkpoints - before.checkpoints,
            u64::from(mode == "normal")
        );
        assert_eq!(after.failed, before.failed);
        assert_eq!(
            viewer
                .query_row(
                    "select value from app_metadata where key='drop-due'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "v"
        );
    }
}

#[test]
fn one_shot_scan_leaves_wal_within_threshold() {
    let _serial = budget_test();
    let temp = support::TempDir::new("wal_one_shot");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = support::viewer_database(&temp);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut viewer = Connection::open(&db).unwrap();
    let output = support::collector()
        .args(["codex", "scan", "--db"])
        .arg(&db)
        .arg("--windows-root")
        .arg(&home)
        .args([
            "--wsl-root",
            "",
            "--wsl-unc-root",
            "",
            "--no-wsl-projects",
            "--json",
        ])
        .env("CODEX_SESSIONS_COLLECTOR_TEST_WAL_FRAMES", "64")
        .env("CODEX_SESSIONS_COLLECTOR_TIMINGS", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(
        log.contains("wal_checkpoint reason=threshold"),
        "fixture must checkpoint: {log}"
    );
    let frames = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(-1));
    let observed = frames.clone();
    viewer
        .wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, n| {
            observed.store(n, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }))
        .unwrap();
    viewer
        .execute(
            "insert into app_metadata values ('one-shot-witness','v','now')",
            [],
        )
        .unwrap();
    let n = frames.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        (1..=66).contains(&n),
        "one-shot residue must be below threshold: {n}"
    );
}
