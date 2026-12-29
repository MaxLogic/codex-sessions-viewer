mod support;

// CXV-218: the memo must preserve the base planner's ordered queue contract.
#[test]
fn a_quiet_cycle_probes_no_record_state() {
    use codex_sessions_collector::store::{write_budget::WriteHoldScope, writer};
    let temp = TempDir::new("quiet_memo");
    let db = paired_database(&temp, "http://127.0.0.1:1");
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let statuses = vec![SourceStatus {
        harness: "codex".to_owned(),
        path: "C:/quiet.jsonl".to_owned(),
        environment: Some("windows".to_owned()),
        status: "available".to_owned(),
        state: "active".to_owned(),
        message: None,
    }];
    for _ in 0..2 {
        writer::apply_scanned_source_statuses(&store.conn, &statuses, &[false]).unwrap();
    }
    let holds = WriteHoldScope::for_phase("statuses");
    let pending = hub_client::pending(&store.conn).unwrap();
    assert_eq!(pending, 1);
    hub_client::test_hooks::reset_status_plan_probes();
    writer::apply_scanned_source_statuses(&store.conn, &statuses, &[false]).unwrap();
    assert_eq!(
        hub_client::test_hooks::status_plan_probes(),
        0,
        "quiet planning must not probe record_state"
    );
    assert_eq!(hub_client::pending(&store.conn).unwrap(), pending);
    assert_eq!(
        holds.report().transactions,
        0,
        "a quiet status plan must not write"
    );
}

use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use codex_sessions_collector::contract::{Envelope, Record, SourceStatus, ThreadName};
use codex_sessions_collector::hub_client;
use codex_sessions_collector::store::{OwnerMode, Store};
use serde_json::{Value, json};
use support::{TempDir, hub_process::Hub, sample_snapshot};

const MACHINE_A_TOKEN: &str = "synthetic-machine-a-token-123456789";
const MACHINE_B_TOKEN: &str = "synthetic-machine-b-token-123456789";
const OWNER_TOKEN: &str = "synthetic-owner-token-123456789012";

#[test]
#[ignore = "run as a child of the hub readiness tests"]
fn hub_report_child_helper() {
    use std::io::{Read, Write};

    let mut mode = String::new();
    std::io::stdin().read_to_string(&mut mode).unwrap();
    println!("fixture: ordinary startup output");
    match mode.as_str() {
        "noisy" => {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            println!("hub listening on http://{}", listener.local_addr().unwrap());
            std::io::stdout().flush().unwrap();
            let (mut socket, _) = listener.accept().unwrap();
            let request_bytes = socket.read(&mut [0; 4096]).unwrap();
            assert!(request_bytes > 0, "health probe sent no request");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        }
        "late-stderr" => {
            std::io::stderr().write_all(&vec![b'x'; 80 * 1024]).unwrap();
            eprintln!("fixture: final stderr diagnostic");
        }
        mode => {
            let address = mode
                .strip_prefix("truncated ")
                .unwrap()
                .parse::<std::net::SocketAddrV4>()
                .unwrap();
            assert!(address.ip().is_loopback());
            eprintln!("fixture: truncated report");
            print!("hub listening on http://{address}");
            std::io::stdout().flush().unwrap();
        }
    }
    // Exit without the test harness appending a newline to stdout.
    std::process::exit(0);
}

fn hub_report_child(mode: &str) -> std::process::Child {
    let mut command = support::test_command(std::env::current_exe().unwrap());
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    command
        .args([
            "--exact",
            "hub_report_child_helper",
            "--ignored",
            "--nocapture",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn_with_input(mode)
        .unwrap()
}

fn hub_report_failure(mode: &str) -> String {
    let result = std::panic::catch_unwind(|| Hub::from_child(hub_report_child(mode)));
    let Err(panic) = result else {
        panic!("hub reported readiness in fixture mode {mode}");
    };
    *panic.downcast::<String>().unwrap()
}

#[test]
fn hub_readiness_requires_a_line_terminator() {
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let message = hub_report_failure(&format!("truncated {}", trap.local_addr().unwrap()));
    assert!(
        message.contains("stdout closed before it reported"),
        "{message}"
    );
    assert!(message.contains("fixture: truncated report"), "{message}");
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn hub_readiness_skips_ordinary_startup_output() {
    let hub = Hub::from_child(hub_report_child("noisy"));
    assert!(hub.url.starts_with("http://127.0.0.1:"));
}

#[test]
fn hub_readiness_failure_keeps_the_stderr_tail() {
    let message = hub_report_failure("late-stderr");
    let (context, stderr) = message.split_once("\nhub stderr:\n").unwrap();
    assert!(context.contains("fixture: ordinary startup output"));
    assert!(stderr.starts_with("[output tail truncated]\n"));
    assert!(stderr.contains("fixture: final stderr diagnostic"));
    assert!(stderr.len() <= 64 * 1024 + "[output tail truncated]\n".len());
}

mod status_memo_differential {
    use super::*;
    use codex_sessions_collector::store::{
        schema::StoreResult,
        write_budget::{WriteBudget, WriteBudgetScope},
        writer,
    };
    use rusqlite::{Connection, OptionalExtension};

    // Frozen 3d16c529e8ee65facb8526419bc5df264a3e4912 plan_delivery.
    // Only names/imports and the status-only record_key arm are adapted.
    fn base_plan_delivery(
        conn: &Connection,
        records: &[Record],
        version: Option<u32>,
    ) -> StoreResult<Vec<bool>> {
        use codex_sessions_collector::{
            contract::{CONTRACT_NAME, CONTRACT_VERSION},
            store::schema::StoreError,
        };
        if !hub_client::queue_enabled(conn)? {
            return Ok(vec![false; records.len()]);
        }
        #[derive(serde::Serialize)]
        struct BorrowedEnvelope<'a> {
            contract: &'static str,
            version: u32,
            #[serde(flatten)]
            record: &'a Record,
        }
        let mut predicted = std::collections::HashMap::new();
        let mut delivery = Vec::with_capacity(records.len());
        for record in records {
            let Record::SourceStatus(status) = record else {
                panic!("status-only oracle");
            };
            let key = format!(
                "status:{}:{}",
                status.harness,
                writer::source_status_id(&status.path)
            );
            let version = version.unwrap_or_else(|| {
                if matches!(record,Record::SourceStatus(status) if status.environment.is_none()) {
                    1
                } else {
                    CONTRACT_VERSION
                }
            });
            let envelope = serde_json::to_string(&BorrowedEnvelope {
                contract: CONTRACT_NAME,
                version,
                record,
            })
            .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
            let hash = codex_sessions_collector::dart::sha256_hex(envelope.as_bytes());
            if !predicted.contains_key(&key) {
                let previous: Option<String> = conn
                    .prepare_cached(
                        "select record_hash from collector_hub_record_state where record_key=?",
                    )?
                    .query_row([&key], |row| row.get(0))
                    .optional()?;
                predicted.insert(key.clone(), previous);
            }
            delivery.push(predicted[&key].as_deref() != Some(&hash));
            predicted.insert(key, Some(hash));
        }
        Ok(delivery)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^ (z >> 31)
        }
        fn pick(&mut self, count: usize) -> usize {
            (self.next() % count as u64) as usize
        }
    }

    fn pool() -> Vec<SourceStatus> {
        (0..24)
            .map(|i| SourceStatus {
                harness: if i < 16 { "codex" } else { "claude" }.to_owned(),
                path: match i % 4 {
                    0 => format!("C:/Memo/{}.jsonl", i / 4),
                    1 => format!("c:/memo/{}.jsonl", i / 4),
                    2 => format!(r"\\wsl.localhost\Ubuntu\home\memo\{i}.jsonl"),
                    _ => format!("C:/memo/{i}.jsonl"),
                },
                environment: Some("windows".to_owned()),
                status: "available".to_owned(),
                state: "active".to_owned(),
                message: None,
            })
            .collect()
    }

    fn input(rng: &mut Rng, previous: &[SourceStatus]) -> Vec<SourceStatus> {
        if !previous.is_empty() && rng.pick(10) < 4 {
            return previous.to_vec();
        }
        let mut statuses = pool();
        for status in &mut statuses {
            status.status = [
                "available",
                "missing",
                "path_unreachable",
                "parse_error",
                "permission_denied",
                "unsupported_format",
                "changed_pending_parse",
            ][rng.pick(7)]
            .to_owned();
            status.state = ["active", "missing"][rng.pick(2)].to_owned();
            status.environment =
                [None, Some("windows".to_owned()), Some("wsl".to_owned())][rng.pick(3)].clone();
            status.message = [
                None,
                Some("first message".to_owned()),
                Some("second message".to_owned()),
            ][rng.pick(3)]
            .clone();
        }
        for i in (1..statuses.len()).rev() {
            let j = rng.pick(i + 1);
            statuses.swap(i, j);
        }
        statuses.truncate(17 + rng.pick(8));
        if rng.pick(10) == 0 {
            let mut duplicate = statuses[rng.pick(statuses.len())].clone();
            duplicate.message = Some("same-key different envelope".to_owned());
            statuses.push(duplicate);
        }
        statuses
    }

    fn queue_state(conn: &Connection) -> Value {
        fn rows(conn: &Connection, sql: &str) -> Vec<Value> {
            let mut stmt = conn.prepare(sql).unwrap();
            let count = stmt.column_count();
            stmt.query_map([], |row| {
                Ok(Value::Array(
                    (0..count)
                        .map(|i| match row.get_ref(i).unwrap() {
                            rusqlite::types::ValueRef::Null => Value::Null,
                            rusqlite::types::ValueRef::Integer(n) => json!(n),
                            rusqlite::types::ValueRef::Text(t) => {
                                json!(std::str::from_utf8(t).unwrap())
                            }
                            other => panic!("unexpected queue field {other:?}"),
                        })
                        .collect(),
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        }
        json!({
            "outbox":rows(conn,"select id,record_key,record_json from collector_upload_outbox order by id"),
            "state":rows(conn,"select record_key,record_hash from collector_hub_record_state order by record_key"),
            "dead":rows(conn,"select outbox_id,record_key,record_json,http_status from collector_upload_dead_letters order by id"),
            "sequence":rows(conn,"select last_sequence,inflight_last_id is null from collector_hub_state")
        })
    }

    #[test]
    fn status_plan_memo_matches_probe_planning_over_generated_queue_events() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_reply = mode.clone();
        let fake = fake_hub(Box::new(move |body| {
            Some(match mode_reply.load(Ordering::Relaxed) {
                1 => (
                    422,
                    json!({"code":"record_rejected","error":"synthetic refusal"}).to_string(),
                ),
                2 => (
                    500,
                    json!({"code":"temporary","error":"synthetic retry"}).to_string(),
                ),
                _ => acknowledge(body),
            })
        }));
        let seeds = std::env::var("CXV218_SEEDS")
            .ok()
            .map(|v| v.parse().unwrap())
            .unwrap_or(300);
        for seed in 0..seeds {
            let mut rng = Rng(seed);
            let reference_temp = TempDir::new("memo_ref");
            let candidate_temp = TempDir::new("memo_cand");
            let a_db = paired_database(&reference_temp, &fake.url);
            let b_db = paired_database(&candidate_temp, &fake.url);
            let a = Store::open(&a_db, OwnerMode::Standalone).unwrap();
            let b = Store::open(&b_db, OwnerMode::Standalone).unwrap();
            // Make trigger-removal mutation decisive, independently of the RNG:
            // a clean, unchanged bucket must notice a foreign DELETE.
            let witness = vec![pool()[3].clone()];
            for _ in 0..2 {
                writer::apply_source_statuses(&a.conn, &witness).unwrap();
                writer::apply_scanned_source_statuses(&b.conn, &witness, &[false]).unwrap();
            }
            for store in [&a, &b] {
                store
                    .conn
                    .execute("delete from collector_hub_record_state", [])
                    .unwrap();
            }
            let expected =
                base_plan_delivery(&a.conn, &[Record::SourceStatus(witness[0].clone())], None)
                    .unwrap();
            writer::apply_source_statuses(&a.conn, &witness).unwrap();
            writer::apply_scanned_source_statuses(&b.conn, &witness, &[false]).unwrap();
            assert_eq!(
                expected,
                hub_client::test_hooks::status_plan(),
                "foreign DELETE witness seed={seed}"
            );
            assert_eq!(queue_state(&a.conn), queue_state(&b.conn));
            let mut previous = Vec::new();
            for step in 0..40 {
                let operation = (step + seed as usize) % 16;
                let selected = pool()[rng.pick(24)].clone();
                let key = format!(
                    "status:{}:{}",
                    selected.harness,
                    writer::source_status_id(&selected.path)
                );
                match operation {
                    0..=4 | 15 => {
                        let statuses = input(&mut rng, &previous);
                        let records: Vec<_> =
                            statuses.iter().cloned().map(Record::SourceStatus).collect();
                        let expected = base_plan_delivery(&a.conn, &records, None).unwrap();
                        let failure = if operation == 15 {
                            Some(rng.pick(8))
                        } else {
                            None
                        };
                        hub_client::test_hooks::fail_status_unit_after(failure);
                        let left = writer::apply_source_statuses(&a.conn, &statuses);
                        hub_client::test_hooks::fail_status_unit_after(failure);
                        let right = writer::apply_scanned_source_statuses(
                            &b.conn,
                            &statuses,
                            &vec![false; statuses.len()],
                        );
                        hub_client::test_hooks::fail_status_unit_after(None);
                        assert_eq!(
                            left.is_ok(),
                            right.is_ok(),
                            "seed={seed} step={step} failure={failure:?}"
                        );
                        if failure.is_none() {
                            left.unwrap();
                            right.unwrap();
                        }
                        assert_eq!(
                            expected,
                            hub_client::test_hooks::status_plan(),
                            "seed={seed} step={step} input={statuses:?}"
                        );
                        previous = statuses;
                    }
                    5 => {
                        let mut snapshot = sample_snapshot(&format!("memo-{}", rng.pick(6)));
                        snapshot.harness = selected.harness.clone();
                        snapshot.source.path = selected.path.clone();
                        snapshot.source.mapped_source_file_path = selected.path.clone();
                        snapshot.session.summary = Some(format!("revision {}", rng.next()));
                        for store in [&a, &b] {
                            writer::apply_session_batch(&store.conn, vec![snapshot.clone()])
                                .unwrap();
                        }
                    }
                    6 => {
                        // Queued reference vanishes; persist_batch prunes it on sync.
                        for store in [&a, &b] {
                            store.conn.execute("delete from sessions where id=(select id from sessions order by id limit 1)",[]).unwrap();
                        }
                    }
                    7..=9 => {
                        mode.store(operation - 7, Ordering::Relaxed);
                        let left = hub_client::sync(
                            &a_db,
                            OwnerMode::Standalone,
                            &fake.url,
                            MACHINE_A_TOKEN,
                        );
                        let right = hub_client::sync(
                            &b_db,
                            OwnerMode::Standalone,
                            &fake.url,
                            MACHINE_A_TOKEN,
                        );
                        assert_eq!(left, right, "seed={seed} step={step}");
                    }
                    10 => {
                        // Both session and orphan-status letters exercise reconciliation.
                        for store in [&a, &b] {
                            let queued: Vec<String> = store.conn.prepare("select record_key from collector_upload_outbox order by id limit 2").unwrap()
                                .query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
                            for key in queued {
                                move_to_dead_letter(&store.conn, &key, None);
                            }
                        }
                        mode.store(0, Ordering::Relaxed);
                        assert_eq!(
                            hub_client::sync(
                                &a_db,
                                OwnerMode::Standalone,
                                &fake.url,
                                MACHINE_A_TOKEN
                            ),
                            hub_client::sync(
                                &b_db,
                                OwnerMode::Standalone,
                                &fake.url,
                                MACHINE_A_TOKEN
                            ),
                            "seed={seed} step={step}"
                        );
                    }
                    11 => {
                        if rng.pick(2) == 0 {
                            assert_eq!(
                                hub_client::disable(&a_db, OwnerMode::Standalone),
                                hub_client::disable(&b_db, OwnerMode::Standalone)
                            );
                            for db in [&a_db, &b_db] {
                                hub_client::enable_for_collection(
                                    db,
                                    OwnerMode::Standalone,
                                    &fake.url,
                                )
                                .unwrap();
                            }
                        } else {
                            assert_eq!(
                                hub_client::resync(
                                    &a_db,
                                    OwnerMode::Standalone,
                                    &fake.url,
                                    MACHINE_A_TOKEN
                                ),
                                hub_client::resync(
                                    &b_db,
                                    OwnerMode::Standalone,
                                    &fake.url,
                                    MACHINE_A_TOKEN
                                )
                            );
                        }
                    }
                    12 => {
                        if rng.pick(2) == 0 {
                            for store in [&a, &b] {
                                writer::apply_source_statuses(
                                    &store.conn,
                                    std::slice::from_ref(&selected),
                                )
                                .unwrap();
                            }
                        } else {
                            let names = vec![ThreadName {
                                harness: selected.harness.clone(),
                                session_id: "memo-0".to_owned(),
                                thread_name: format!("name {}", rng.next()),
                            }];
                            for store in [&a, &b] {
                                writer::apply_thread_names(&store.conn, &names).unwrap();
                            }
                        }
                    }
                    13 => {
                        // Foreign SQL is deliberately outside the Rust writer inventory.
                        let variant = rng.pick(8);
                        for store in [&a, &b] {
                            foreign_conflict_write(&store.conn, &key, variant);
                        }
                    }
                    14 => {
                        for store in [&a, &b] {
                            store.conn.execute("update sessions set scan_status='missing',source_state='missing'",[]).unwrap();
                        }
                        assert_eq!(
                            codex_sessions_collector::hub_backfill::backfill(
                                &a_db,
                                OwnerMode::Standalone
                            ),
                            codex_sessions_collector::hub_backfill::backfill(
                                &b_db,
                                OwnerMode::Standalone
                            )
                        );
                        // A reference size refusal exercises reconciliation without allocating
                        // a 48 MiB status for every generated operation.
                        for store in [&a, &b] {
                            store.conn.execute("insert into collector_upload_outbox(record_key,record_json,created_at_utc) values('status:codex:oversize',?,'now')",[json!({"outbox_ref":"session_snapshot","bytes":hub_client::LEGACY_MAX_RECORD_BYTES+1}).to_string()]).unwrap();
                        }
                        mode.store(0, Ordering::Relaxed);
                        assert_eq!(
                            hub_client::sync(
                                &a_db,
                                OwnerMode::Standalone,
                                &fake.url,
                                MACHINE_A_TOKEN
                            ),
                            hub_client::sync(
                                &b_db,
                                OwnerMode::Standalone,
                                &fake.url,
                                MACHINE_A_TOKEN
                            )
                        );
                    }
                    _ => unreachable!(),
                }
                assert_eq!(
                    queue_state(&a.conn),
                    queue_state(&b.conn),
                    "seed={seed} step={step} op={operation} input={previous:?}"
                );
            }
            if seed % 25 == 0 {
                eprintln!("CXV218 differential completed seed={seed} operations=40");
            }
        }
    }

    fn scan(store: &Store, statuses: &[SourceStatus]) -> usize {
        hub_client::test_hooks::reset_status_plan_probes();
        writer::apply_scanned_source_statuses(&store.conn, statuses, &vec![false; statuses.len()])
            .unwrap();
        hub_client::test_hooks::status_plan_probes()
    }

    fn foreign_conflict_write(conn: &Connection, key: &str, variant: usize) {
        conn.execute_batch("pragma recursive_triggers=off").unwrap();
        if variant == 4 {
            conn.execute("insert or replace into collector_hub_record_state(record_key,record_hash) values('thread:conflict-source','foreign')", []).unwrap();
        }
        let sql = [
            "delete from collector_hub_record_state where record_key=?1",
            "update collector_hub_record_state set record_hash='foreign SQL' where record_key=?1",
            "insert or replace into collector_hub_record_state(record_key,record_hash) values(?1,'foreign SQL')",
            "replace into collector_hub_record_state(record_key,record_hash) values(?1,'foreign SQL')",
            "update or replace collector_hub_record_state set record_key=?1 where record_key='thread:conflict-source'",
            "insert or replace into collector_hub_record_state(rowid,record_key,record_hash) values(1,?1,'foreign SQL')",
            "update or replace collector_hub_record_state set rowid=1 where record_key=?1",
            "replace into collector_hub_record_state(rowid,record_key,record_hash) values(1,?1,'foreign SQL')",
        ][variant];
        let result = conn.execute(sql, [key]);
        if variant >= 5 {
            assert!(result.is_err(), "rowid DML must be rejected: {sql}");
        } else {
            result.unwrap();
        }
    }

    #[test]
    fn conflict_victim_dml_redelivers_or_rejects_rowid_access() {
        let temp = TempDir::new("conflict_dml");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses = [pool()[3].clone()];
        let key = format!(
            "status:codex:{}",
            writer::source_status_id(&statuses[0].path)
        );
        scan(&store, &statuses);
        scan(&store, &statuses);
        for variant in 0..8 {
            foreign_conflict_write(&store.conn, &key, variant);
            scan(&store, &statuses);
            assert_eq!(
                hub_client::test_hooks::status_plan(),
                vec![variant < 5],
                "variant={variant}"
            );
            assert_eq!(scan(&store, &statuses), 0);
        }
    }

    #[test]
    fn rowid_conflict_replace_cannot_silently_remove_a_memoized_status() {
        let temp = TempDir::new("replace_victim");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses = [pool()[3].clone()];
        scan(&store, &statuses);
        assert_eq!(scan(&store, &statuses), 0);
        store
            .conn
            .execute("delete from collector_upload_outbox", [])
            .unwrap();
        codex_sessions_collector::store::connection::ensure().unwrap();
        let foreign = Connection::open(&db).unwrap();
        foreign
            .execute_batch("pragma recursive_triggers=off")
            .unwrap();
        let replaced = foreign.execute("insert or replace into collector_hub_record_state(rowid,record_key,record_hash) select rowid,'thread:replacement','replacement' from collector_hub_record_state where record_key like 'status:%'", []);
        scan(&store, &statuses);
        assert_eq!(
            hub_client::test_hooks::status_plan(),
            vec![replaced.is_ok()],
            "a successful implicit deletion must redeliver; WITHOUT ROWID must reject it"
        );
    }

    #[test]
    fn failed_disable_finishes_its_reset_before_reenable() {
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let temp = TempDir::new("disable_resume");
        let url = "http://127.0.0.1:1";
        let db = paired_database(&temp, url);
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses = [pool()[3].clone()];
        scan(&store, &statuses);
        store.conn.execute_batch("begin immediate").unwrap();
        for i in 0..4096 {
            store.conn.execute("insert into collector_hub_record_state(record_key,record_hash) values(?,'previous')", [format!("status:codex:{i:06}")]).unwrap();
        }
        store.conn.execute_batch("commit").unwrap();
        store.conn.execute_batch("create trigger fail_reset before delete on collector_hub_record_state when old.record_key='status:codex:002048' begin select raise(abort,'injected second chunk'); end").unwrap();
        assert!(hub_client::disable(&db, OwnerMode::Standalone).is_err());
        store.conn.execute_batch("drop trigger fail_reset").unwrap();
        drop(store);
        hub_client::enable_for_collection(&db, OwnerMode::Standalone, url).unwrap();
        let reopened = Store::open(&db, OwnerMode::Standalone).unwrap();
        let remaining: i64 = reopened
            .conn
            .query_row("select count(*) from collector_hub_record_state", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            remaining, 0,
            "enable must finish the durable reset before consuming surviving hashes"
        );
        scan(&reopened, &statuses);
        assert_eq!(hub_client::test_hooks::status_plan(), vec![true]);
        assert_eq!(hub_client::pending(&reopened.conn).unwrap(), 1);
    }

    #[test]
    fn interrupted_reset_matches_atomic_reset_after_every_commit_and_recovery_path() {
        reset_boundary_consumers(0..5);
    }

    #[test]
    fn interrupted_reset_recovers_before_full_session_ingest_at_every_boundary() {
        reset_boundary_consumers(5..6);
    }

    #[test]
    fn interrupted_reset_recovers_before_delta_ingest_at_every_boundary() {
        reset_boundary_consumers(6..7);
    }

    fn reset_session_options(
        path: &std::path::Path,
    ) -> codex_sessions_collector::codex::scanner::ScanOptions {
        use codex_sessions_collector::{
            codex::{
                parser::SourceType,
                scanner::{ScanOptions, ScanRoot},
            },
            path_mapping::PathMapper,
        };
        ScanOptions {
            roots: vec![ScanRoot {
                path: path.display().to_string(),
                availability_root_path: None,
                source_type: SourceType::Windows,
                source_state: "active",
            }],
            mapper: PathMapper::new(""),
            parser: Default::default(),
            parser_workers: 1,
            wsl_root_retry_delays: vec![],
            thread_names: Default::default(),
            force: false,
        }
    }

    fn reset_boundary_consumers(consumers: std::ops::Range<usize>) {
        use codex_sessions_collector::{
            codex,
            resume::{self, Resume, ResumePolicy, ResumePolicyScope},
            store::checkpoints,
        };
        let _policy = ResumePolicyScope::enter(ResumePolicy::testing());
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
        for kind in ["disable", "resync"] {
            for boundary in 0..=3 {
                for consumer in consumers.clone() {
                    let temp = TempDir::new("reset_boundary");
                    let reference_temp = TempDir::new("reset_atomic");
                    let db = paired_database(&temp, &fake.url);
                    let reference_db = paired_database(&reference_temp, &fake.url);
                    let statuses = [pool()[3].clone()];
                    let source = temp.path().join("reset-session.jsonl");
                    let options = reset_session_options(&source);
                    let prefix = format!(
                        "{}\n{}\n",
                        json!({"type":"session_meta","payload":{"id":"reset-session"}}),
                        json!({"type":"event_msg","payload":{"type":"user_message","message":"first"}})
                    );
                    std::fs::write(&source, &prefix).unwrap();
                    for path in [&db, &reference_db] {
                        let store = Store::open(path, OwnerMode::Standalone).unwrap();
                        scan(&store, &statuses);
                        scan(&store, &statuses);
                        if consumer == 6 {
                            let parsed = codex::parser::parse_file_with(
                                source.to_str().unwrap(),
                                options.parser,
                                Resume::Fresh(ResumePolicy::testing()),
                            )
                            .unwrap();
                            let snapshot =
                                codex::snapshot_for(&options, &options.roots[0], &parsed.success);
                            let checkpoint =
                                parsed.checkpoint.expect("seed must create a checkpoint");
                            writer::apply_session_batch_with_checkpoints(
                                &store.conn,
                                vec![snapshot],
                                std::collections::HashMap::from([(
                                    checkpoint.source_path.clone(),
                                    checkpoint,
                                )]),
                                Some(options.parser.into()),
                            )
                            .unwrap();
                        }
                        store.conn.execute_batch("begin immediate").unwrap();
                        for i in 0..4096 {
                            store.conn.execute("insert into collector_hub_record_state(record_key,record_hash) values(?,'previous')", [format!("status:codex:{i:06}")]).unwrap();
                        }
                        store.conn.execute_batch("commit").unwrap();
                    }
                    std::fs::write(&source, prefix + &format!("{}\n", json!({"type":"event_msg","payload":{"type":"agent_message","message":"appended"}}))).unwrap();
                    // Frozen pre-chunk reset SQL, not the current reset on both sides.
                    let reference = Store::open(&reference_db, OwnerMode::Standalone).unwrap();
                    reference.conn.execute_batch(if kind == "disable" {
                "begin immediate; update collector_hub_state set enabled=0,inflight_batch_id=null,inflight_last_id=null; delete from collector_upload_outbox; delete from collector_upload_dead_letters; delete from collector_hub_record_state; commit;"
            } else {
                "begin immediate; update collector_hub_state set last_sequence=0,inflight_batch_id=null,inflight_last_id=null; delete from collector_hub_record_state; commit;"
            }).unwrap();
                    hub_client::test_hooks::fail_reset_after_commit(Some(boundary));
                    let result = if kind == "disable" {
                        hub_client::disable(&db, OwnerMode::Standalone).map(|_| ())
                    } else {
                        hub_client::resync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN)
                            .map(|_| ())
                    };
                    hub_client::test_hooks::fail_reset_after_commit(None);
                    assert!(
                        result
                            .unwrap_err()
                            .contains("injected failure after reset commit"),
                        "{kind}/{boundary}/{consumer}"
                    );
                    // Reopen from disk after the reset's lease/connection were dropped.
                    let reopened = Store::open(&db, OwnerMode::Standalone).unwrap();
                    let pending: bool = reopened.conn.query_row("select exists(select 1 from app_metadata where key='collector_hub_reset_intent')", [], |r| r.get(0)).unwrap();
                    assert_eq!(pending, boundary < 3);
                    if pending {
                        assert!(
                            !reopened
                                .conn
                                .query_row("select enabled from collector_hub_state", [], |r| r
                                    .get::<_, bool>(0))
                                .unwrap()
                        );
                        reopened.conn.execute_batch("begin immediate").unwrap();
                        assert!(
                            hub_client::queue_enabled(&reopened.conn).is_err(),
                            "cannot recover/consume hashes inside an existing transaction"
                        );
                        assert!(
                            hub_client::enqueue_session(
                                &reopened.conn,
                                "unused",
                                "codex",
                                "C:/unused",
                                "now",
                                false
                            )
                            .is_err()
                        );
                        reopened.conn.execute_batch("rollback").unwrap();
                    }
                    drop(reopened);
                    for (path, memo) in [(&reference_db, false), (&db, true)] {
                        match consumer {
                            0 => hub_client::enable_for_collection(
                                path,
                                OwnerMode::Standalone,
                                &fake.url,
                            )
                            .unwrap(),
                            1 => {
                                hub_client::sync(
                                    path,
                                    OwnerMode::Standalone,
                                    &fake.url,
                                    MACHINE_A_TOKEN,
                                )
                                .unwrap();
                            }
                            2 => {
                                let store = Store::open(path, OwnerMode::Standalone).unwrap();
                                if memo {
                                    scan(&store, &statuses);
                                } else {
                                    writer::apply_source_statuses(&store.conn, &statuses).unwrap();
                                }
                            }
                            3 => {
                                let result = codex_sessions_collector::hub_backfill::backfill(
                                    path,
                                    OwnerMode::Standalone,
                                );
                                assert_eq!(result.is_ok(), kind == "resync");
                            }
                            4 => {
                                let store = Store::open(path, OwnerMode::Standalone).unwrap();
                                writer::apply_source_statuses(&store.conn, &statuses).unwrap();
                            }
                            5 => {
                                let store = Store::open(path, OwnerMode::Standalone).unwrap();
                                let parsed = codex::parser::parse_file_with(
                                    source.to_str().unwrap(),
                                    options.parser,
                                    Resume::Disabled,
                                )
                                .unwrap();
                                let snapshot = codex::snapshot_for(
                                    &options,
                                    &options.roots[0],
                                    &parsed.success,
                                );
                                assert_eq!(
                                    writer::apply_session_batch(&store.conn, vec![snapshot])
                                        .unwrap(),
                                    1
                                );
                            }
                            6 => {
                                let store = Store::open(path, OwnerMode::Standalone).unwrap();
                                let loaded = checkpoints::load(
                                    &store.conn,
                                    "codex",
                                    source.to_str().unwrap(),
                                    ResumePolicy::testing(),
                                )
                                .unwrap()
                                .unwrap();
                                let receipt = resume::ResumeReceipt::from(&loaded);
                                let parsed = codex::parser::parse_file_with(
                                    source.to_str().unwrap(),
                                    options.parser,
                                    Resume::From(loaded),
                                )
                                .unwrap();
                                let snapshot = codex::snapshot_for(
                                    &options,
                                    &options.roots[0],
                                    &parsed.success,
                                );
                                let delta = resume::SessionDelta::new(
                                    snapshot,
                                    parsed.scope.expect("must resume"),
                                    parsed.checkpoint,
                                    &receipt,
                                );
                                assert_eq!(
                                    writer::apply_session_deltas(&store.conn, vec![delta]).unwrap(),
                                    [writer::DeltaOutcome::Applied]
                                );
                            }
                            _ => unreachable!(),
                        }
                    }
                    let actual = Store::open(&db, OwnerMode::Standalone).unwrap();
                    assert_eq!(
                        queue_state(&actual.conn),
                        queue_state(&reference.conn),
                        "{kind}/{boundary}/{consumer}"
                    );
                    if consumer >= 5 {
                        use codex_sessions_collector::hub_snapshot::{self, Children};
                        for id in support::rows(&actual.conn, "select id from sessions order by id")
                        {
                            let id = id["id"].as_str().unwrap();
                            assert_eq!(
                                serde_json::to_value(
                                    hub_snapshot::build(&actual.conn, id, Children::Include)
                                        .unwrap()
                                )
                                .unwrap(),
                                serde_json::to_value(
                                    hub_snapshot::build(&reference.conn, id, Children::Include)
                                        .unwrap()
                                )
                                .unwrap(),
                                "stored snapshot {kind}/{boundary}/{consumer}"
                            );
                        }
                        assert_eq!(
                            support::rows(
                                &actual.conn,
                                "select session_row_id,consumed_bytes,hex(state),content_hash from session_parse_checkpoints order by session_row_id"
                            ),
                            support::rows(
                                &reference.conn,
                                "select session_row_id,consumed_bytes,hex(state),content_hash from session_parse_checkpoints order by session_row_id"
                            ),
                            "checkpoint {kind}/{boundary}/{consumer}"
                        );
                    }
                    let enabled = |store: &Store| {
                        store
                            .conn
                            .query_row("select enabled from collector_hub_state", [], |r| {
                                r.get::<_, bool>(0)
                            })
                            .unwrap()
                    };
                    assert_eq!(enabled(&actual), enabled(&reference));
                    let remaining: i64 = actual.conn.query_row("select count(*) from collector_hub_record_state where record_key >= 'status:codex:000000' and record_key <= 'status:codex:004095'", [], |r| r.get(0)).unwrap();
                    assert_eq!(remaining, 0);
                    assert!(!actual.conn.query_row("select exists(select 1 from app_metadata where key='collector_hub_reset_intent')", [], |r| r.get::<_,bool>(0)).unwrap());
                    for path in [&reference_db, &db] {
                        hub_client::enable_for_collection(path, OwnerMode::Standalone, &fake.url)
                            .unwrap();
                    }
                    writer::apply_source_statuses(&reference.conn, &statuses).unwrap();
                    scan(&actual, &statuses);
                    assert_eq!(
                        queue_state(&actual.conn),
                        queue_state(&reference.conn),
                        "next scan {kind}/{boundary}/{consumer}"
                    );
                    assert_eq!(
                        hub_client::pending(&actual.conn).unwrap(),
                        if consumer >= 5 && kind == "resync" {
                            2
                        } else {
                            1
                        },
                        "no discarded delivery may be suppressed; session consumers also queue their changed session"
                    );
                }
            }
        }
    }

    #[test]
    fn next_scan_of_a_harness_drains_its_dirty_keys() {
        let temp = TempDir::new("dirty_harness");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let mut absent = pool()[3].clone();
        absent.harness = "absent-harness".to_owned();
        scan(&store, &[absent.clone()]);
        store.conn.execute("delete from collector_hub_record_state where record_key like 'status:absent-harness:%'", []).unwrap();
        scan(&store, &[pool()[3].clone()]);
        let count = || {
            store.conn.query_row("select count(*) from hub_status_plan_dirty where record_key like 'status:absent-harness:%'", [], |r| r.get::<_,i64>(0)).unwrap()
        };
        assert_eq!(count(), 1, "an absent harness retains its dirty rows");
        scan(&store, &[absent]);
        assert_eq!(count(), 0);
    }

    #[test]
    fn resync_or_disable_enable_plans_every_status_again() {
        let temp = TempDir::new("memo_reset");
        let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
        let db = paired_database(&temp, &fake.url);
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses: Vec<_> = pool()
            .into_iter()
            .filter(|s| s.path.starts_with("C:/memo/"))
            .collect();
        scan(&store, &statuses);
        assert_eq!(scan(&store, &statuses), 0);
        hub_client::resync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
        assert_eq!(scan(&store, &statuses), statuses.len());
        assert!(hub_client::test_hooks::status_plan().into_iter().all(|v| v));
        hub_client::disable(&db, OwnerMode::Standalone).unwrap();
        assert_eq!(scan(&store, &statuses), 0);
        hub_client::enable_for_collection(&db, OwnerMode::Standalone, &fake.url).unwrap();
        assert_eq!(scan(&store, &statuses), statuses.len());
        assert!(hub_client::test_hooks::status_plan().into_iter().all(|v| v));
    }

    #[test]
    fn a_reconciled_status_dead_letter_is_planned_again() {
        let temp = TempDir::new("memo_letter");
        let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
        let db = paired_database(&temp, &fake.url);
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let mut status = pool()[3].clone();
        status.status = "parse_error".to_owned();
        status.message = Some("exact input differs from reconstructed status".to_owned());
        let statuses = [status];
        scan(&store, &statuses);
        assert_eq!(scan(&store, &statuses), 0);
        let key = format!(
            "status:codex:{}",
            writer::source_status_id(&statuses[0].path)
        );
        move_to_dead_letter(&store.conn, &key, None);
        let report =
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
        assert_eq!(report.requeued, 1);
        assert_eq!(scan(&store, &statuses), 1);
        assert_eq!(hub_client::test_hooks::status_plan(), vec![true]);
    }

    #[test]
    fn a_session_ingest_reprobes_only_its_status() {
        let temp = TempDir::new("memo_ingest");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses: Vec<_> = pool()
            .into_iter()
            .filter(|s| s.path.starts_with("C:/memo/"))
            .collect();
        scan(&store, &statuses);
        assert_eq!(scan(&store, &statuses), 0);
        let mut snapshot = sample_snapshot("memo-ingest");
        snapshot.source.path = statuses[0].path.clone();
        snapshot.source.mapped_source_file_path = statuses[0].path.clone();
        writer::apply_session_batch(&store.conn, vec![snapshot]).unwrap();
        assert_eq!(scan(&store, &statuses), 1);
        assert_eq!(
            hub_client::test_hooks::status_plan()
                .into_iter()
                .filter(|v| *v)
                .count(),
            1
        );
    }

    #[test]
    fn a_foreign_record_state_write_invalidates_its_key() {
        let temp = TempDir::new("memo_foreign");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses = [pool()[3].clone()];
        let key = format!(
            "status:codex:{}",
            writer::source_status_id(&statuses[0].path)
        );
        scan(&store, &statuses);
        assert_eq!(scan(&store, &statuses), 0);
        for sql in [
            "update collector_hub_record_state set record_hash='foreign' where record_key=?1",
            "delete from collector_hub_record_state where record_key=?1",
            "update collector_hub_record_state set record_key='thread:renamed' where record_key=?1",
            "insert or replace into collector_hub_record_state(record_key,record_hash) values(?1,'replaced')",
        ] {
            store.conn.execute(sql, [&key]).unwrap();
            assert_eq!(scan(&store, &statuses), 1, "{sql}");
            assert_eq!(hub_client::test_hooks::status_plan(), vec![true], "{sql}");
            assert_eq!(scan(&store, &statuses), 0);
        }
    }

    #[test]
    fn one_new_status_probes_one_bucket() {
        use sha2::{Digest, Sha256};
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            ..WriteBudget::default()
        });
        let temp = TempDir::new("memo_bucket");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let mut statuses: Vec<_> = (0..5000)
            .map(|i| {
                let mut s = pool()[3].clone();
                s.path = format!("C:/bucket/{i}.jsonl");
                s
            })
            .collect();
        assert_eq!(scan(&store, &statuses), 5000);
        assert_eq!(scan(&store, &statuses), 0);
        let mut next = statuses[0].clone();
        next.path = "C:/bucket/new.jsonl".to_owned();
        let bucket = |s: &SourceStatus| {
            let hash = Sha256::digest(
                format!("status:codex:{}", writer::source_status_id(&s.path)).as_bytes(),
            );
            u16::from_be_bytes([hash[0], hash[1]]) & 1023
        };
        let expected = statuses
            .iter()
            .filter(|s| bucket(s) == bucket(&next))
            .count()
            + 1;
        statuses.push(next);
        assert_eq!(scan(&store, &statuses), expected);
        assert_eq!(
            hub_client::test_hooks::status_plan()
                .into_iter()
                .filter(|v| *v)
                .count(),
            1
        );
    }

    #[test]
    fn same_key_duplicates_redeliver_as_today() {
        let temp = TempDir::new("memo_dupes");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let mut second = pool()[3].clone();
        second.message = Some("other content".to_owned());
        let statuses = [pool()[3].clone(), second];
        for _ in 0..3 {
            scan(&store, &statuses);
            assert_eq!(hub_client::test_hooks::status_plan(), vec![true, true]);
        }
    }

    #[test]
    fn upgrade_from_previous_schema_probes_once_then_memoizes() {
        use codex_sessions_collector::store::schema::{MIGRATIONS, SUPPORTED_SCHEMA_VERSION};
        let memo = MIGRATIONS
            .iter()
            .find(|entry| entry.filename.ends_with("_hub_status_plan_memo.sql"))
            .unwrap();
        // Cover the memo's original upgrade and the current previous version.
        for version in [memo.version - 1, SUPPORTED_SCHEMA_VERSION - 1] {
            let temp = TempDir::new("memo_upgrade");
            let db = temp.path().join("local.sqlite");
            let original = Store::open(&db, OwnerMode::Standalone).unwrap();
            let original = previous_schema_fixture(original, version);
            let db = std::path::PathBuf::from(&original.path);
            assert_eq!(
                codex_sessions_collector::store::schema::last_applied_version(&original.conn)
                    .unwrap(),
                version
            );
            drop(original);
            let store = Store::open(&db, OwnerMode::Standalone).unwrap();
            store.conn.execute("insert into collector_hub_state(id,enabled,hub_url,machine_id) values(1,1,'http://127.0.0.1:1','machine-a')",[]).unwrap();
            let statuses = [pool()[3].clone()];
            assert_eq!(scan(&store, &statuses), 1);
            assert_eq!(scan(&store, &statuses), 0);
        }
    }

    #[test]
    fn a_partial_scan_never_commits_its_memo() {
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            soft: Duration::from_secs(10),
            ..WriteBudget::default()
        });
        let temp = TempDir::new("memo_partial");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let statuses: Vec<_> = (0..1200)
            .map(|i| {
                let mut s = pool()[3].clone();
                s.path = format!("C:/partial/{i}.jsonl");
                s
            })
            .collect();
        hub_client::test_hooks::fail_status_unit_after(Some(600));
        let error = writer::apply_scanned_source_statuses(
            &store.conn,
            &statuses,
            &vec![false; statuses.len()],
        )
        .unwrap_err();
        hub_client::test_hooks::fail_status_unit_after(None);
        assert_eq!(error.to_string(), "injected status unit failure");
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 500);
        assert_eq!(
            store
                .conn
                .query_row("select count(*) from hub_status_plan", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(scan(&store, &statuses), 1200);
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 1200);
        assert_eq!(scan(&store, &statuses), 0);
    }

    #[test]
    fn a_memo_failure_rolls_back_its_final_delivery() {
        let _budget = WriteBudgetScope::enter(WriteBudget {
            gap: Duration::ZERO,
            soft: Duration::from_secs(10),
            ..WriteBudget::default()
        });
        for count in [1, 500, 501] {
            let temp = TempDir::new("memo_atomic");
            let db = paired_database(&temp, "http://127.0.0.1:1");
            let store = Store::open(&db, OwnerMode::Standalone).unwrap();
            let statuses: Vec<_> = (0..count)
                .map(|i| {
                    let mut status = pool()[3].clone();
                    status.path = format!("C:/atomic/{i}.jsonl");
                    status
                })
                .collect();
            store.conn.execute_batch("create trigger fail_memo before insert on hub_status_plan begin select raise(abort,'synthetic memo failure'); end;").unwrap();
            let error =
                writer::apply_scanned_source_statuses(&store.conn, &statuses, &vec![false; count])
                    .unwrap_err();
            assert!(
                error.to_string().contains("synthetic memo failure"),
                "{error}"
            );
            let committed_prefix = if count > 500 { 500 } else { 0 };
            assert_eq!(hub_client::pending(&store.conn).unwrap(), committed_prefix);
            assert_eq!(
                store
                    .conn
                    .query_row("select count(*) from collector_hub_record_state", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                committed_prefix
            );
            store.conn.execute_batch("drop trigger fail_memo").unwrap();
            assert_eq!(scan(&store, &statuses), count);
            assert_eq!(hub_client::pending(&store.conn).unwrap(), count as i64);
            assert_eq!(scan(&store, &statuses), 0);
        }
    }

    #[test]
    fn exact_envelope_changes_ignore_the_membership_hint() {
        let temp = TempDir::new("memo_envelope");
        let db = paired_database(&temp, "http://127.0.0.1:1");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let mut status = pool()[3].clone();
        scan(&store, std::slice::from_ref(&status));
        let mut legacy = Envelope::new(Record::SourceStatus(status.clone()));
        legacy.version = 1;
        store.apply(vec![legacy]).unwrap();
        assert_eq!(scan(&store, std::slice::from_ref(&status)), 1);
        assert_eq!(hub_client::test_hooks::status_plan(), vec![true]);
        for field in 0..4 {
            match field {
                0 => status.message = Some("new message".to_owned()),
                1 => status.environment = None,
                2 => status.environment = Some("wsl".to_owned()),
                _ => status.path = status.path.to_uppercase(),
            }
            writer::apply_scanned_source_statuses(
                &store.conn,
                std::slice::from_ref(&status),
                &[true],
            )
            .unwrap();
            assert_eq!(
                hub_client::test_hooks::status_plan(),
                vec![true],
                "field {field}"
            );
            writer::apply_scanned_source_statuses(
                &store.conn,
                std::slice::from_ref(&status),
                &[true],
            )
            .unwrap();
            assert_eq!(hub_client::test_hooks::status_plan(), vec![false]);
        }
    }

    #[test]
    #[ignore = "requires this lane's disposable 78,000-session snapshot copy"]
    fn measure_status_plan_reset_holds_on_owned_snapshot() {
        use codex_sessions_collector::store::write_budget::WriteHoldScope;
        let path = std::path::PathBuf::from(
            std::env::var_os("CXV218_MEASURE_DB").expect("owned measurement copy"),
        );
        let root = std::path::Path::new(r"F:\dev-artifacts\runs\codex-sessions-viewer-t3-1212ccce\orchestrate-collector-io\laneD").canonicalize().unwrap();
        let path = path.canonicalize().unwrap();
        assert!(path.starts_with(root));
        assert_eq!(path.file_name().unwrap(), "viewer.sqlite");
        let store = Store::open(&path, OwnerMode::Viewer).unwrap();
        let fake = fake_hub(Box::new(|_| {
            panic!("resync must only verify, never upload snapshot content")
        }));
        store
            .conn
            .execute(
                "update app_metadata set value='machine-a' where key='machine_id'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "update collector_hub_state set machine_id='machine-a',hub_url=?",
                [&fake.url],
            )
            .unwrap();
        store
            .conn
            .execute_batch(
                "create temp table reset_state as select * from collector_hub_record_state;",
            )
            .unwrap();
        let count: i64 = store
            .conn
            .query_row(
                "select count(*) from reset_state where record_key like 'status:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(count >= 70_000, "representative status population: {count}");
        for operation in ["resync", "disable"] {
            for sample in 0..3 {
                store.conn.execute_batch("begin immediate; delete from collector_hub_record_state; insert into collector_hub_record_state select * from reset_state; delete from hub_status_plan_dirty; update collector_hub_state set enabled=1; commit;").unwrap();
                let holds = WriteHoldScope::for_phase("hub");
                let started = Instant::now();
                match operation {
                    "resync" => {
                        hub_client::resync(&path, OwnerMode::Viewer, &fake.url, MACHINE_A_TOKEN)
                            .unwrap();
                    }
                    _ => {
                        hub_client::disable(&path, OwnerMode::Viewer).unwrap();
                    }
                }
                let elapsed = started.elapsed();
                let report = holds.report();
                let dirty: i64 = store
                    .conn
                    .query_row("select count(*) from hub_status_plan_dirty", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(dirty, count);
                eprintln!(
                    "CXV218_RESET_HOLD {}",
                    json!({"operation":operation,"sample":sample,"status_keys":count,"dirty_keys":dirty,"milliseconds":elapsed.as_secs_f64()*1000.0,"write_hold":report})
                );
                // This is a measurement, including indivisible SQLite COMMIT
                // outliers. Report every sample rather than stopping before
                // disable's samples when a resync checkpoint is slow.
            }
        }
    }
}

fn start(temp: &TempDir) -> Hub {
    start_with(temp, json!({}))
}

#[test]
#[should_panic(expected = "hub: hub credentials must contain at least 24 characters")]
fn hub_start_failure_includes_stderr() {
    let temp = TempDir::new("hub_bad_config");
    start_with(&temp, json!({"owner_token": "too-short"}));
}

fn start_with(temp: &TempDir, extra: Value) -> Hub {
    let config = temp.path().join("hub.json");
    let mut value = json!({
        "owner_token": OWNER_TOKEN,
        "machines": {"machine-a": MACHINE_A_TOKEN, "machine-b": MACHINE_B_TOKEN}
    });
    for (key, item) in extra.as_object().unwrap() {
        value[key] = item.clone();
    }
    std::fs::write(&config, value.to_string()).unwrap();
    Hub::start(&temp.path().join("hub-data"), &config, None)
}

fn upload(
    hub: &Hub,
    token: &str,
    sequence: i64,
    batch: &str,
    records: Vec<Value>,
) -> Result<Value, ureq::Error> {
    let mut response = ureq::post(format!("{}/v1/ingest", hub.url))
        .header("Authorization", format!("Bearer {token}"))
        .send_json(json!({
            "protocol": 1, "sequence": sequence, "batch_id": batch, "records": records
        }))?;
    response.body_mut().read_json()
}

fn query(hub: &Hub, machine: &str, args: &[&str]) -> Value {
    let mut response = ureq::post(format!("{}/v1/query", hub.url))
        .header("Authorization", format!("Bearer {OWNER_TOKEN}"))
        .send_json(json!({"protocol":1,"machine":machine,"args":args}))
        .unwrap();
    response.body_mut().read_json().unwrap()
}

fn record(session: &str) -> Value {
    serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(
        sample_snapshot(session),
    ))))
    .unwrap()
}

fn session_count(hub: &Hub, machine: &str) -> usize {
    query(hub, machine, &["sessions", "--limit", "10"])["results"]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn authoritative_reparses_reach_the_hub_even_when_the_file_is_unchanged() {
    let temp = TempDir::new("reparse_sync");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let mut snapshot = sample_snapshot("reparse");
    snapshot.tool_calls.clear();
    for index in 1..3 {
        let mut message = snapshot.messages[0].clone();
        message.index = index;
        snapshot.messages.push(message);
    }
    let mut observed = Vec::new();
    for (version, count) in [(4, 3), (5, 1), (5, 0)] {
        snapshot.session.parser_version = version;
        snapshot.messages.truncate(count);
        codex_sessions_collector::store::writer::apply_session_batch_with_checkpoints(
            &store.conn,
            vec![snapshot.clone()],
            Default::default(),
            Some(codex_sessions_collector::codex::parser::ParserOptions::default().into()),
        )
        .unwrap();
        hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
        observed.push((
            hub_rows(&temp, "select count(*) from sessions"),
            hub_rows(&temp, "select parser_version from sessions"),
            hub_rows(&temp, "select count(*) from messages"),
        ));
    }
    assert_eq!(observed, [(1, 4, 3), (1, 5, 1), (1, 5, 0)]);
}

#[test]
fn incomplete_upgrade_replay_does_not_override_the_declared_message_count() {
    let temp = TempDir::new("parsed_count");
    let store = Store::open(&temp.path().join("local.sqlite"), OwnerMode::Standalone).unwrap();
    let mut wire = record("counted");
    for (version, declared, expected) in [(4, None, 1), (5, Some(1), 1), (5, None, 0)] {
        wire["record"]["session"]["parser_version"] = json!(version);
        wire["record"]["session"]["parsed_message_count"] = json!(declared);
        if version > 4 {
            wire["record"]["messages"] = json!([]);
        }
        let parsed = codex_sessions_collector::contract::parse_line(&wire.to_string()).unwrap();
        store.apply(vec![parsed]).unwrap();
        let actual: i64 = store
            .conn
            .query_row("select count(*) from messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn same_revision_replays_preserve_local_and_hub_messages() {
    let temp = TempDir::new("revision_replay");
    let hub = start(&temp);
    let store = Store::open(&temp.path().join("local.sqlite"), OwnerMode::Standalone).unwrap();
    let mut full = sample_snapshot("replay");
    for index in 1..3 {
        let mut message = full.messages[0].clone();
        message.index = index;
        message.content_plain = format!("retained {index}");
        full.messages.push(message);
    }
    let mut states = Vec::new();
    for (sequence, count, anonymous) in [
        (1, 3, false),
        (2, 1, false),
        (3, 0, false),
        (4, 3, true),
        (5, 1, false),
    ] {
        let mut snapshot = full.clone();
        snapshot.messages.truncate(count);
        if anonymous {
            snapshot.session.session_id = None;
            snapshot.source.path = snapshot.source.path.to_uppercase();
        }
        if sequence == 5 {
            snapshot.source.size += 1;
        }
        let envelope = Envelope::new(Record::SessionSnapshot(Box::new(snapshot)));
        let wire = serde_json::to_value(&envelope).unwrap();
        store.apply(vec![envelope]).unwrap();
        upload(
            &hub,
            MACHINE_A_TOKEN,
            sequence,
            &format!("replay-{sequence}"),
            vec![wire],
        )
        .unwrap();
        let state = |sql| {
            let local = store
                .conn
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap();
            (local, hub_rows(&temp, sql))
        };
        states.push((
            state("select count(*) from sessions"),
            state("select count(*) from messages"),
        ));
    }
    let retained = ((1, 1), (3, 3));
    assert_eq!(
        states,
        [retained, retained, retained, retained, ((1, 1), (1, 1))]
    );

    // Only the local parser can authoritatively reparse an unchanged file.
    full.source.size += 1;
    full.messages.clear();
    full.tool_calls.clear();
    codex_sessions_collector::store::writer::apply_session_batch_with_checkpoints(
        &store.conn,
        vec![full],
        Default::default(),
        Some(codex_sessions_collector::codex::parser::ParserOptions::default().into()),
    )
    .unwrap();
    assert_eq!(
        store
            .conn
            .query_row("select count(*) from messages", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn hub_authenticates_and_keeps_machine_histories_separate() {
    let temp = TempDir::new("hub_auth");
    let hub = start(&temp);
    assert!(upload(&hub, "bad-token", 1, "a-1", vec![record("same-id")]).is_err());
    assert_eq!(
        upload(&hub, MACHINE_A_TOKEN, 1, "a-1", vec![record("same-id")]).unwrap()["duplicate"],
        false
    );
    assert_eq!(
        upload(&hub, MACHINE_A_TOKEN, 1, "a-1", vec![record("same-id")]).unwrap()["duplicate"],
        true
    );
    assert_eq!(session_count(&hub, "machine-a"), 1);
    assert_eq!(
        upload(&hub, MACHINE_B_TOKEN, 1, "b-1", vec![record("same-id")]).unwrap()["duplicate"],
        false
    );
    assert_eq!(session_count(&hub, "machine-b"), 1);
    assert!(
        upload(
            &hub,
            MACHINE_A_TOKEN,
            1,
            "different-batch",
            vec![record("different")]
        )
        .is_err()
    );
    assert!(upload(&hub, MACHINE_A_TOKEN, 3, "a-3", vec![record("different")]).is_err());
    assert_eq!(session_count(&hub, "machine-a"), 1);
}

#[test]
fn out_of_order_and_explicit_missing_status_preserve_newer_data() {
    let temp = TempDir::new("hub_order");
    let hub = start(&temp);
    let first = record("revisioned");
    assert!(upload(&hub, MACHINE_A_TOKEN, 1, "a-1", vec![first.clone()]).is_ok());
    let mut newer = first.clone();
    newer["record"]["source"]["modified_utc"] = json!("2026-09-11T10:00:00Z");
    newer["record"]["session"]["last_message_at_utc"] = json!("2026-09-11T10:00:00Z");
    newer["record"]["messages"][0]["content_plain"] = json!("newer content");
    assert!(upload(&hub, MACHINE_A_TOKEN, 2, "a-2", vec![newer.clone()]).is_ok());
    assert!(upload(&hub, MACHINE_A_TOKEN, 1, "a-1", vec![first.clone()]).is_ok());
    let db = temp.path().join("hub-data/machine-a.sqlite");
    codex_sessions_collector::store::connection::ensure().unwrap();
    let connection = rusqlite::Connection::open(db).unwrap();
    let text: String = connection
        .query_row("select content_plain from messages limit 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(text, "newer content");
    let source_path: String = connection
        .query_row("select source_file_path from sessions limit 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    drop(connection);
    let status = Envelope::new(Record::SourceStatus(SourceStatus {
        harness: "codex".to_owned(),
        path: source_path,
        environment: Some("windows".to_owned()),
        status: "missing".to_owned(),
        state: "missing".to_owned(),
        message: None,
    }));
    assert!(
        upload(
            &hub,
            MACHINE_A_TOKEN,
            3,
            "a-3",
            vec![serde_json::to_value(status).unwrap()]
        )
        .is_ok()
    );
    // Missing source is an explicit lifecycle update, not deletion of history.
    codex_sessions_collector::store::connection::ensure().unwrap();
    let connection =
        rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite")).unwrap();
    let state: String = connection
        .query_row("select source_state from sessions limit 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(state, "missing");
    drop(connection);
    assert_eq!(session_count(&hub, "machine-a"), 1);
    assert!(upload(&hub, MACHINE_A_TOKEN, 4, "a-4", vec![newer]).is_ok());
    assert_eq!(session_count(&hub, "machine-a"), 1);
}

#[test]
fn hub_rejects_foreign_identity_and_protocol_without_creating_history() {
    let temp = TempDir::new("hub_reject");
    let hub = start(&temp);
    let mut foreign = record("foreign");
    foreign["record"]["machine_id"] = json!("machine-b");
    assert!(upload(&hub, MACHINE_A_TOKEN, 1, "foreign", vec![foreign]).is_err());
    let bad = ureq::post(format!("{}/v1/ingest", hub.url))
        .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
        .send_json(json!({"protocol":99,"sequence":1,"batch_id":"bad","records":[]}));
    assert!(bad.is_err());
    assert_eq!(session_count(&hub, "machine-a"), 0);
}

#[test]
fn hub_recovers_an_empty_database_left_between_bootstrap_and_identity_assignment() {
    let temp = TempDir::new("hub_empty_identity_recovery");
    let path = temp.path().join("hub-data/machine-a.sqlite");
    let original = Store::open(&path, OwnerMode::Standalone)
        .unwrap()
        .machine_id()
        .unwrap()
        .unwrap();
    assert_ne!(original, "machine-a");
    let hub = start(&temp);
    assert_eq!(session_count(&hub, "machine-a"), 0);
    let store = Store::open(&path, OwnerMode::Standalone).unwrap();
    assert_eq!(store.machine_id().unwrap().as_deref(), Some("machine-a"));
}

#[test]
fn owner_annotations_survive_source_reingestion_and_reject_stale_edits() {
    let temp = TempDir::new("hub_annotations");
    let hub = start(&temp);
    let source = record("annotated");
    upload(
        &hub,
        MACHINE_A_TOKEN,
        1,
        "annotation-source",
        vec![source.clone()],
    )
    .unwrap();
    let reference =
        query(&hub, "machine-a", &["sessions", "--limit", "10"])["results"][0]["reference"]
            .as_str()
            .unwrap()
            .to_owned();
    let identity = json!({"protocol":1,"machine":"machine-a","reference":reference});
    let denied = ureq::post(format!("{}/v1/annotations", hub.url))
        .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
        .send_json(&identity);
    assert!(denied.is_err());
    let mut response = ureq::post(format!("{}/v1/annotations", hub.url))
        .header("Authorization", format!("Bearer {OWNER_TOKEN}"))
        .send_json(&identity)
        .unwrap();
    let initial: Value = response.body_mut().read_json().unwrap();
    assert_eq!(initial["revision"], 0);
    let edit = json!({"protocol":1,"machine":"machine-a","reference":reference,
        "expected_revision":0,"title":"Hub title","notes":"Private hub note"});
    let mut response = ureq::post(format!("{}/v1/annotations/edit", hub.url))
        .header("Authorization", format!("Bearer {OWNER_TOKEN}"))
        .send_json(&edit)
        .unwrap();
    let saved: Value = response.body_mut().read_json().unwrap();
    assert_eq!(saved["revision"], 1);
    assert!(
        ureq::post(format!("{}/v1/annotations/edit", hub.url))
            .header("Authorization", format!("Bearer {OWNER_TOKEN}"))
            .send_json(&edit)
            .is_err()
    );
    upload(&hub, MACHINE_A_TOKEN, 2, "source-retry", vec![source]).unwrap();
    let mut response = ureq::post(format!("{}/v1/annotations", hub.url))
        .header("Authorization", format!("Bearer {OWNER_TOKEN}"))
        .send_json(&identity)
        .unwrap();
    let after: Value = response.body_mut().read_json().unwrap();
    assert_eq!(
        (
            after["revision"].as_i64(),
            after["title"].as_str(),
            after["notes"].as_str()
        ),
        (Some(1), Some("Hub title"), Some("Private hub note"))
    );
}

#[test]
fn locally_committed_records_survive_failed_upload_and_restart() {
    let temp = TempDir::new("hub_outbox_restart");
    let mut hub = start(&temp);
    let db = temp.path().join("local.sqlite");
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .conn
            .execute(
                "update app_metadata set value = 'machine-a' where key = 'machine_id'",
                [],
            )
            .unwrap();
    }
    let enable = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["hub", "enable", "--hub-url", &hub.url, "--standalone"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        enable.status.success(),
        "{}",
        String::from_utf8_lossy(&enable.stderr)
    );
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot("queued-session"),
            )))])
            .unwrap();
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 1);
        // Persisted pre-upgrade v1 bytes, including unknown fields and spacing,
        // must survive failed delivery and restart without reserialization.
        let raw = serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot("queued-session"),
        ))))
        .unwrap();
        let legacy = raw.replacen(
            "\"version\":2",
            "\"version\":1, \"future_field\":{\"preserve\":true}",
            1,
        );
        store
            .conn
            .execute(
                "update collector_upload_outbox set record_json=?",
                [&legacy],
            )
            .unwrap();
        std::fs::write(temp.path().join("legacy-record.txt"), legacy).unwrap();
    }
    hub.stop();
    let offline = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["hub", "sync", "--standalone"])
        .arg(&db)
        .env("CODEX_SESSIONS_HUB_MACHINE_TOKEN", MACHINE_A_TOKEN)
        .output()
        .unwrap();
    assert!(!offline.status.success());
    let local_query = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["query", "sessions", "--db"])
        .arg(&db)
        .args(["--limit", "10"])
        .output()
        .unwrap();
    assert!(
        local_query.status.success(),
        "{}",
        String::from_utf8_lossy(&local_query.stderr)
    );
    let local: Value = serde_json::from_slice(&local_query.stdout).unwrap();
    assert_eq!(local["results"].as_array().unwrap().len(), 1);
    hub = Hub::start(
        &temp.path().join("hub-data"),
        &temp.path().join("hub.json"),
        None,
    );
    // The fixture's hub moved ports. Keep the pairing and delivery state.
    let reopened = Store::open(&db, OwnerMode::Standalone).unwrap();
    assert_eq!(
        reopened
            .conn
            .execute(
                "update collector_hub_state set hub_url = ? where id = 1",
                [&hub.url],
            )
            .unwrap(),
        1
    );
    drop(reopened);
    let denied = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["hub", "sync", "--standalone"])
        .arg(&db)
        .env("CODEX_SESSIONS_HUB_MACHINE_TOKEN", "wrong-token")
        .output()
        .unwrap();
    assert!(!denied.status.success());
    {
        let reopened = Store::open(&db, OwnerMode::Standalone).unwrap();
        assert_eq!(hub_client::pending(&reopened.conn).unwrap(), 1);
        // The client persisted its in-flight batch and the server committed
        // it, but the acknowledgment was lost. Retrying must accept the
        // duplicate ack.
        let (id, queued): (i64, String) = reopened
            .conn
            .query_row(
                "select id, record_json from collector_upload_outbox order by id limit 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let batch_id = format!("machine-a:1:{id}:00112233aabbccdd");
        reopened
            .conn
            .execute(
                "update collector_hub_state set inflight_batch_id = ?, inflight_last_id = ? where id = 1",
                rusqlite::params![batch_id, id],
            )
            .unwrap();
        let envelope: Value = serde_json::from_str(&queued).unwrap();
        assert_eq!(
            queued,
            std::fs::read_to_string(temp.path().join("legacy-record.txt")).unwrap()
        );
        assert_eq!(envelope["version"], 1);
        assert_eq!(
            upload(&hub, MACHINE_A_TOKEN, 1, &batch_id, vec![envelope]).unwrap()["duplicate"],
            false
        );
    }
    let delivered = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["hub", "sync", "--standalone"])
        .arg(&db)
        .env("CODEX_SESSIONS_HUB_MACHINE_TOKEN", MACHINE_A_TOKEN)
        .output()
        .unwrap();
    assert!(
        delivered.status.success(),
        "{}",
        String::from_utf8_lossy(&delivered.stderr)
    );
    let report: Value = serde_json::from_slice(&delivered.stdout).unwrap();
    assert_eq!(
        (
            report["sent"].as_u64(),
            report["pending"].as_i64(),
            report["last_sequence"].as_i64()
        ),
        (Some(1), Some(0), Some(1))
    );
    assert_eq!(session_count(&hub, "machine-a"), 1);
    let again = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["hub", "sync", "--standalone"])
        .arg(&db)
        .env("CODEX_SESSIONS_HUB_MACHINE_TOKEN", MACHINE_A_TOKEN)
        .output()
        .unwrap();
    assert!(again.status.success());
    let report: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(
        (report["sent"].as_u64(), report["pending"].as_i64()),
        (Some(0), Some(0))
    );
    assert_eq!(session_count(&hub, "machine-a"), 1);
}

#[test]
fn typed_v1_sessions_queue_references_and_are_sent_as_v2() {
    use codex_sessions_collector::contract::parse_line;
    let temp = TempDir::new("mixed_version_outbox");
    let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let mut legacy = serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(
        sample_snapshot("legacy"),
    ))))
    .unwrap();
    legacy["version"] = json!(1);
    let legacy_status = json!({"contract":"codex-sessions-viewer.ingest","version":1,"kind":"source_status","record":{"harness":"codex","path":"C:/legacy-error","status":"parse_error","state":"active","environment":"linux"}});
    let mut native = sample_snapshot("native");
    native.source.environment = "linux".to_owned();
    store
        .apply(vec![
            parse_line(&legacy.to_string()).unwrap(),
            parse_line(&legacy_status.to_string()).unwrap(),
            Envelope::new(Record::SessionSnapshot(Box::new(native))),
        ])
        .unwrap();
    let mut statement = store
        .conn
        .prepare("select record_json from collector_upload_outbox order by id")
        .unwrap();
    let rows: Vec<Value> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    assert_eq!(rows[0], json!({"outbox_ref":"session_snapshot"}));
    assert_eq!(rows[1]["version"], 1);
    assert!(rows[1]["record"].get("environment").is_none());
    assert_eq!(rows[2], json!({"outbox_ref":"session_snapshot"}));
    drop(statement);
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(report.sent, 3);
    let bodies = fake.bodies.lock().unwrap();
    let sent = bodies[0]["records"].as_array().unwrap();
    assert_eq!(
        sent.iter()
            .map(|r| r["version"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 1, 2]
    );
    assert_eq!(sent[2]["record"]["source"]["environment"], "linux");
}

#[test]
fn upgraded_hub_reads_v1_and_native_v2_without_changing_http_protocol() {
    let temp = TempDir::new("native_hub_contract");
    let hub = start(&temp);
    let mut legacy = serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(
        sample_snapshot("legacy"),
    ))))
    .unwrap();
    legacy["version"] = json!(1);
    let mut native = sample_snapshot("native");
    native.source.environment = "macos".to_owned();
    native.source.path = "C:/windows/wsl/native.jsonl".to_owned();
    let native =
        serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(native)))).unwrap();
    upload(
        &hub,
        MACHINE_A_TOKEN,
        1,
        "mixed-version",
        vec![legacy, native],
    )
    .unwrap();
    let mut response = ureq::post(format!("{}/v1/query", hub.url))
        .header("Authorization", format!("Bearer {OWNER_TOKEN}"))
        .send_json(json!({"protocol":1,"machine":"machine-a","args":["sessions","--limit","10"]}))
        .unwrap();
    let data: Value = response.body_mut().read_json().unwrap();
    assert_eq!(data["version"], 2);
    let environments: Vec<&str> = data["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["environment"].as_str().unwrap())
        .collect();
    assert!(
        environments.contains(&"windows") && environments.contains(&"macos"),
        "{data}"
    );
}

/// A standalone local database with machine-a's identity, paired with `url`.
fn paired_database(temp: &TempDir, url: &str) -> std::path::PathBuf {
    let db = temp.path().join("local.sqlite");
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .conn
            .execute(
                "update app_metadata set value = 'machine-a' where key = 'machine_id'",
                [],
            )
            .unwrap();
    }
    hub_client::enable_for_collection(&db, OwnerMode::Standalone, url).unwrap();
    db
}

fn hub_command(db: &std::path::Path, command: &str, token: &str) -> std::process::Output {
    support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
        .args(["hub", command, "--standalone"])
        .arg(db)
        .env("CODEX_SESSIONS_HUB_MACHINE_TOKEN", token)
        .output()
        .unwrap()
}

fn json_output(output: &std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn hub_rows(temp: &TempDir, sql: &str) -> i64 {
    codex_sessions_collector::store::connection::ensure().unwrap();
    rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite"))
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn large_snapshot(session: &str) -> Envelope {
    let mut snapshot = sample_snapshot(session);
    let tool = snapshot.tool_calls[0].clone();
    snapshot.tool_calls = (0..12_544)
        .map(|index| {
            let mut tool = tool.clone();
            tool.tool_index = index;
            tool.output_preview = format!("tool {index}: {}", "x".repeat(4096));
            tool
        })
        .collect();
    let envelope = Envelope::new(Record::SessionSnapshot(Box::new(snapshot)));
    let bytes = serde_json::to_vec(&envelope).unwrap().len();
    assert!(bytes > 48 * 1024 * 1024 && bytes < 56 * 1024 * 1024);
    envelope
}

fn move_to_dead_letter(conn: &rusqlite::Connection, key: &str, status: Option<u16>) {
    conn.execute(
        "insert into collector_upload_dead_letters(outbox_id, record_key, record_json,
         created_at_utc, failed_at_utc, http_status, error)
         select id, record_key, record_json, created_at_utc, 'now', ?,
         'record exceeds the hub upload size limit and was not sent'
         from collector_upload_outbox where record_key = ?",
        rusqlite::params![status, key],
    )
    .unwrap();
    assert_eq!(
        conn.execute(
            "delete from collector_upload_outbox where record_key = ?",
            [key]
        )
        .unwrap(),
        1
    );
}

#[test]
fn records_above_the_old_48_mib_limit_are_delivered_and_their_dead_letters_cleared() {
    let temp = TempDir::new("large_delivery");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    store.apply(vec![large_snapshot("large-a")]).unwrap();
    move_to_dead_letter(&store.conn, "session:session:large-a", None);
    store.apply(vec![large_snapshot("large-b")]).unwrap();
    let local_counts: (i64, i64, i64) = store
        .conn
        .query_row(
            "select count(*), sum(message_count), sum(tool_call_count) from sessions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let local_bytes: i64 = store
        .conn
        .query_row(
            "select sum(length(cast(output_preview as blob))) from tool_calls",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        local_bytes > 48 * 1024 * 1024,
        "tool previews must survive local apply"
    );
    drop(store);
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(report["requeued_dead_letters"], 1, "{report}");
    assert_eq!(report["dead_lettered"], 0);
    assert!(report["sent"].as_u64().unwrap() >= local_counts.0 as u64);
    assert_eq!(report["pending"], 0);
    assert_eq!(
        json_output(&hub_command(&db, "status", ""))["dead_letters"],
        0
    );
    assert_eq!(
        hub_rows(&temp, "select count(*) from sessions"),
        local_counts.0
    );
    assert_eq!(
        hub_rows(&temp, "select sum(message_count) from sessions"),
        local_counts.1
    );
    assert_eq!(
        hub_rows(&temp, "select sum(tool_call_count) from sessions"),
        local_counts.2
    );
    assert_eq!(
        hub_rows(
            &temp,
            "select sum(length(cast(output_preview as blob))) from tool_calls"
        ),
        local_bytes
    );
}

// Compare retained contract fields through SQL, independently of rebuild_current.
// Database-generated row IDs, clocks and viewer-only annotations are excluded.
fn retained_replay_state(conn: &rusqlite::Connection, session: &str) -> Value {
    let id = format!("session:{session}");
    let queries = [
        "select session_id,thread_name,thread_source,parent_thread_id,forked_from_id,history_base_thread_id,history_base_end_ordinal,history_base_end_byte_offset,subagent_history_start_ordinal,usage_projection_status,agent_nickname,agent_role,subagent_depth,title,summary,working_directory_display,working_directory_platform,working_directory_unc,models_used,input_tokens,output_tokens,cached_input_tokens,total_tokens,parser_version,source_file_path,source_file_unc_path,display_path,platform_path,file_size,modified_utc from sessions where id='$id'",
        "select message_index,author_type,raw_type,created_at_utc,first_line,content_plain,content_preview,content_truncated,token_input,token_output,token_cached,token_total,model,has_tool_calls,has_error from messages where session_id='$id' order by message_index",
        "select t.tool_index,m.message_index,t.tool_name,t.status,t.started_at_utc,t.finished_at_utc,t.input_preview,t.output_preview,t.output_truncated,t.error_message from tool_calls t left join messages m on m.id=t.message_id where t.session_id='$id' order by t.tool_index",
        "select source_record_ordinal,rollout_ordinal,turn_ordinal,epoch,occurred_at_utc,model,input_tokens,cached_input_tokens,cache_write_input_tokens,output_tokens,reasoning_output_tokens,total_tokens,derivation,branch_scope,event_fingerprint from usage_events where session_row_id='$id' order by source_record_ordinal",
        "select source_record_ordinal,provider,request_input_tokens,model_context_window,billable_units_json from usage_event_inputs where session_row_id='$id' order by source_record_ordinal",
        "select e.source_record_ordinal,c.display_path_raw,c.unc_path_raw from usage_events e left join usage_path_contexts c on c.id=e.path_context_id where e.session_row_id='$id' order by e.source_record_ordinal",
        "select extra_json from session_source_extras where session_row_id='$id'",
        "select path_key from session_path_keys where session_id='$id' order by path_key",
    ];
    Value::Array(
        queries
            .into_iter()
            .map(|sql| json!(support::rows(conn, &sql.replace("$id", &id))))
            .collect(),
    )
}

fn enrich_replay_snapshot(
    snapshot: &mut codex_sessions_collector::contract::SessionSnapshot,
    label: &str,
) {
    use codex_sessions_collector::contract::UsageRecord;
    snapshot.session.thread_name = Some(format!("parsed-{label}"));
    snapshot.session.thread_source = Some("subagent".into());
    snapshot.session.parent_thread_id = Some(format!("parent-{label}"));
    snapshot.session.forked_from_id = Some(format!("fork-{label}"));
    snapshot.session.history_base_thread_id = Some(format!("base-{label}"));
    snapshot.session.history_base_end_ordinal_exclusive = Some(3);
    snapshot.session.history_base_end_byte_offset = Some(128);
    snapshot.session.subagent_history_start_ordinal = Some(4);
    snapshot.session.agent_nickname = Some(format!("agent-{label}"));
    snapshot.session.agent_role = Some("worker".into());
    snapshot.session.subagent_depth = Some(2);
    snapshot.session.title = Some(format!("title-{label}"));
    snapshot.session.summary = Some(format!("summary-{label}"));
    snapshot.session.working_directory_unc = Some(r"\\synthetic\share\project".into());
    snapshot.session.models = vec!["model-a".into(), format!("model-{label}")];
    snapshot.extra = Some(json!({"label":label,"nested":{"retained":true}}));
    let message = &mut snapshot.messages[0];
    message.first_line = format!("first-{label}");
    message.content_preview = format!("preview-{label}");
    message.content_plain = format!("content-{label}");
    message.content_truncated = true;
    message.has_tool_calls = true;
    message.has_error = true;
    message.model = Some(format!("model-{label}"));
    message.usage = UsageRecord {
        input_tokens: Some(123),
        output_tokens: Some(13),
        cached_input_tokens: Some(23),
        total_tokens: Some(136),
        ..UsageRecord::default()
    };
    let tool = &mut snapshot.tool_calls[0];
    tool.input_preview = format!("input-{label}");
    tool.output_preview = format!("output-{label}");
    tool.output_truncated = true;
    tool.status = "error".into();
    tool.error_message = Some(format!("error-{label}"));
    tool.started_at_utc = Some("2026-09-10T10:00:02Z".into());
    tool.finished_at_utc = Some("2026-09-10T10:00:03Z".into());
    for event in &mut snapshot.usage_events {
        event.rollout_ordinal = Some(event.source_record_ordinal + 2);
        event.provider = Some("openai".into());
        event.request_input_tokens = Some(111);
        event.model_context_window = Some(128_000);
        event.billable_units = Some(json!({"web_search_calls":5}).as_object().unwrap().clone());
        event.usage.cached_input_tokens = Some(23);
        event.usage.cache_write_input_tokens = Some(7);
        event.usage.reasoning_output_tokens = Some(3);
        event.branch_scope = "ambiguous".into();
        event.working_directory_unc = Some(r"\\synthetic\share\project".into());
        event.model = Some(format!("model-{label}"));
    }
}

#[test]
fn dead_letter_reconciliation_preserves_current_state_across_event_permutations() {
    const SEED: u64 = 0x201_2026;
    let temp = TempDir::new("replay_class");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    // Fixture construction does not exercise fairness; the sync below uses
    // the production budget. The separate chunk test proves real 150 ms gaps.
    use codex_sessions_collector::store::write_budget::{WriteBudget, WriteBudgetScope};
    let fixture_budget = WriteBudgetScope::enter(WriteBudget {
        gap: Duration::ZERO,
        ..WriteBudget::default()
    });
    let mut cases = Vec::new();
    for clock in [-1, 0, 1] {
        for status_key in [false, true] {
            for reverse_parse in [false, true] {
                for dead_b in [false, true] {
                    for delivered in [false, true] {
                        for deleted in [false, true] {
                            for missing in [false, true] {
                                cases.push((
                                    clock,
                                    status_key,
                                    reverse_parse,
                                    dead_b,
                                    delivered,
                                    deleted,
                                    missing,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    let mut random = SEED;
    for index in (1..cases.len()).rev() {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        cases.swap(index, random as usize % (index + 1));
    }
    eprintln!(
        "replay class seed={SEED:#x}, cases={}, clocks=-1/0/+1 second; snapshot/status keys; A/B parse order; dead A/B; deliver/no-deliver; delete/keep; active/missing; separate thread names; merged/path identities; rich retained fields",
        cases.len()
    );
    let mut sequence = 0;
    let mut expected = Vec::new();
    for (index, &(clock, status_key, reverse_parse, dead_b, delivered, deleted, missing)) in
        cases.iter().enumerate()
    {
        let session = format!("class-{index}");
        let mut a = sample_snapshot(&session);
        enrich_replay_snapshot(&mut a, &format!("A-{index}"));
        let mut b = a.clone();
        enrich_replay_snapshot(&mut b, &format!("B-{index}"));
        let (first, newest) = if reverse_parse {
            (b.clone(), a.clone())
        } else {
            (a.clone(), b.clone())
        };
        // Exercise a path-derived identity becoming a stable session identity.
        // Its old dead letter must never resurrect the merged fallback row.
        let fallback = if index % 2 == 0 {
            let mut provisional = first.clone();
            provisional.session.session_id = None;
            let id = codex_sessions_collector::store::writer::session_row_id(
                "codex",
                None,
                &provisional.source.path,
            );
            store
                .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                    provisional,
                )))])
                .unwrap();
            move_to_dead_letter(&store.conn, &format!("session:{id}"), None);
            Some(id)
        } else {
            None
        };
        store
            .apply(vec![
                Envelope::new(Record::SessionSnapshot(Box::new(first))),
                Envelope::new(Record::SessionSnapshot(Box::new(newest.clone()))),
            ])
            .unwrap();
        // Apply separately as real independent parse commits, without relying on a clock ordering.
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                newest.clone(),
            )))])
            .unwrap();
        let old_name = thread_name(&session, &format!("old-name-{index}"));
        let current_name = thread_name(&session, &format!("current-name-{index}"));
        store.apply(vec![old_name, current_name.clone()]).unwrap();
        if let Some(id) = &fallback {
            assert_eq!(
                store
                    .conn
                    .query_row("select count(*) from sessions where id=?", [id], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        let rich = retained_replay_state(&store.conn, &session);
        let path = newest.source.path.clone();
        let current_status = status_record(&path, if missing { "missing" } else { "available" });
        store.apply(vec![current_status.clone()]).unwrap();
        if delivered {
            sequence += 1;
            upload(
                &hub,
                MACHINE_A_TOKEN,
                sequence,
                &format!("class-delivery-{index}"),
                vec![
                    serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(
                        newest.clone(),
                    ))))
                    .unwrap(),
                    serde_json::to_value(current_status).unwrap(),
                    serde_json::to_value(current_name).unwrap(),
                ],
            )
            .unwrap();
        }
        let key = format!("session:session:{session}");
        let status = format!(
            "status:codex:{}",
            codex_sessions_collector::store::writer::source_status_id(&path)
        );
        store
            .conn
            .execute(
                "delete from collector_upload_outbox where record_key in (?, ?)",
                rusqlite::params![key, status],
            )
            .unwrap();
        let payload = if status_key {
            // A historical lifecycle event opposite to the latest authoritative path state.
            status_record(&path, if missing { "available" } else { "missing" })
        } else {
            Envelope::new(Record::SessionSnapshot(Box::new(if dead_b {
                b
            } else {
                a
            })))
        };
        store.conn.execute("insert into collector_upload_dead_letters(outbox_id,record_key,record_json,created_at_utc,failed_at_utc,http_status,error)
            values (1,?,?, '2026-10-27T12:00:00Z','now',null,'synthetic local size refusal')",
            rusqlite::params![if status_key { &status } else { &key }, serde_json::to_string(&payload).unwrap()]).unwrap();
        let parsed = format!(
            "2026-10-27T{}Z",
            match clock {
                -1 => "11:59:59",
                0 => "12:00:00",
                _ => "12:00:01",
            }
        );
        store
            .conn
            .execute(
                "update sessions set last_parsed_utc=? where id=?",
                rusqlite::params![parsed, format!("session:{session}")],
            )
            .unwrap();
        if deleted {
            store
                .conn
                .execute(
                    "delete from sessions where id=?",
                    [format!("session:{session}")],
                )
                .unwrap();
        }
        // Deleted local paths have no new state to send; the protocol retains
        // previously delivered history rather than deleting it remotely.
        let state = if !deleted || delivered {
            Some((
                newest.messages[0].content_plain.clone(),
                if missing { "missing" } else { "available" }.to_owned(),
                if missing { "missing" } else { "active" }.to_owned(),
            ))
        } else {
            None
        };
        // Independent thread-name events have been delivered with the reference
        // state above; clear local pending names so reconstruction must carry it.
        store
            .conn
            .execute(
                "delete from collector_upload_outbox where record_key=?",
                [format!("thread:codex:{session}")],
            )
            .unwrap();
        expected.push((session, state, rich, fallback));
    }
    store
        .conn
        .execute(
            "update collector_hub_state set last_sequence=? where id=1",
            [sequence],
        )
        .unwrap();
    drop(fixture_budget);
    drop(store);
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    codex_sessions_collector::store::connection::ensure().unwrap();
    let remote = rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite")).unwrap();
    let mut failures = Vec::new();
    use rusqlite::OptionalExtension;
    for (index, (session, state, rich, fallback)) in expected.iter().enumerate() {
        let actual: Option<(String,String,String)> = remote.query_row(
            "select m.content_plain,s.scan_status,s.source_state from sessions s left join messages m on m.session_id=s.id where s.id=?",
            [format!("session:{session}")], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().unwrap();
        if state.is_some() {
            let actual_rich = retained_replay_state(&remote, session);
            if &actual_rich != rich {
                failures.push(format!(
                    "case {index}: retained fields differ: expected {rich}, got {actual_rich}"
                ));
            }
        }
        if let Some(id) = fallback {
            assert_eq!(
                remote
                    .query_row("select count(*) from sessions where id=?", [id], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0,
                "merged identity resurrected in case {index}"
            );
        }
        if &actual != state {
            failures.push(format!(
                "case {index} {:?}: expected {state:?}, got {actual:?}",
                cases[index]
            ));
        }
    }
    let remaining = json_output(&hub_command(&db, "status", ""))["dead_letters"]
        .as_i64()
        .unwrap();
    assert!(
        failures.is_empty() && remaining == 0,
        "seed={SEED:#x}, remaining={remaining}, report={report}, failures={}\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn reconciliation_preserves_retained_parse_error_history_and_status_only_paths() {
    let temp = TempDir::new("rebuild_entity");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let snapshot = sample_snapshot("retained-error");
    let path = snapshot.source.path.clone();
    let expected = snapshot.messages[0].content_plain.clone();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            snapshot,
        )))])
        .unwrap();
    move_to_dead_letter(&store.conn, "session:session:retained-error", None);
    store
        .apply(vec![status_record(&path, "parse_error")])
        .unwrap();
    let placeholder = r"C:\synthetic\never-parsed.jsonl";
    store
        .apply(vec![status_record(placeholder, "parse_error")])
        .unwrap();
    let status_key = format!(
        "status:codex:{}",
        codex_sessions_collector::store::writer::source_status_id(placeholder)
    );
    move_to_dead_letter(&store.conn, &status_key, None);
    store
        .conn
        .execute("delete from collector_upload_outbox", [])
        .unwrap();
    drop(store);
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(report["dead_lettered"], 0, "{report}");
    assert_eq!(
        hub_rows(&temp, "select count(*) from messages"),
        1,
        "retained parsed history must reach the hub"
    );
    codex_sessions_collector::store::connection::ensure().unwrap();
    let remote = rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite")).unwrap();
    let actual:(String,String)=remote.query_row("select content_plain,scan_status from messages join sessions on sessions.id=messages.session_id where sessions.id='session:retained-error'",[],|row|Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!(actual, (expected, "parse_error".to_owned()));
    assert_eq!(
        hub_rows(&temp, "select count(*) from sessions"),
        2,
        "one parsed session and one status-only placeholder"
    );
    assert_eq!(
        json_output(&hub_command(&db, "status", ""))["dead_letters"],
        0
    );
}

#[test]
fn an_already_delivered_newer_snapshot_is_not_overwritten_by_an_old_dead_letter() {
    let temp = TempDir::new("delivered_newer");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let old = sample_snapshot("already-newer");
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            old.clone(),
        )))])
        .unwrap();
    move_to_dead_letter(&store.conn, "session:session:already-newer", None);
    // Same file revision and row counts: only the committed content changes.
    // An old collector retained A when acknowledging B and removing its outbox row.
    let mut newer = old;
    newer.messages[0].content_plain = "NEW".to_owned();
    let envelope = Envelope::new(Record::SessionSnapshot(Box::new(newer)));
    store.apply(vec![envelope.clone()]).unwrap();
    upload(
        &hub,
        MACHINE_A_TOKEN,
        1,
        "old-collector-delivered-b",
        vec![serde_json::to_value(envelope).unwrap()],
    )
    .unwrap();
    store
        .conn
        .execute_batch(
            "delete from collector_upload_outbox;
        update collector_hub_state set last_sequence = 1 where id = 1",
        )
        .unwrap();
    // Equal commit clocks must not hide stale replay.
    store.conn.execute("update sessions set last_parsed_utc=(select created_at_utc from collector_upload_dead_letters limit 1)", []).unwrap();
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from messages where content_plain = 'NEW'"
        ),
        1
    );
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from messages where content_plain = 'NEW'"
        ),
        1
    );
    assert_eq!(report["requeued_dead_letters"], 1, "{report}");
    assert_eq!(report["pruned_dead_letters"], 0);
    assert_eq!(report["sent"], 2);
    assert_eq!(
        local_count(
            &db,
            "select count(*) from messages where content_plain = 'NEW'"
        ),
        1
    );
    assert_eq!(
        json_output(&hub_command(&db, "status", ""))["dead_letters"],
        0
    );
}

#[test]
fn stale_orphaned_and_delivered_dead_letters_are_pruned() {
    let temp = TempDir::new("prune_delivery");
    let hub = start(&temp);
    let local_db = temp.path().join("local.sqlite");
    let real_url = hub.url.clone();
    let fake = fake_hub(Box::new(move |body| {
        let ack: Value = ureq::post(format!("{real_url}/v1/ingest"))
            .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
            .send_json(body)
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        // Introduce a refusal after start-of-sync pruning, before the ack:
        // only acknowledgement reconciliation can remove this one.
        codex_sessions_collector::store::connection::ensure().unwrap();
        let conn = rusqlite::Connection::open(&local_db).unwrap();
        assert_eq!(
            conn.execute(
                "insert into collector_upload_dead_letters(outbox_id, record_key, record_json,
             created_at_utc, failed_at_utc, http_status, error)
             select id, record_key, record_json, created_at_utc, 'now', 409, 'synthetic refusal'
             from collector_upload_outbox where record_key = 'session:session:delivered'",
                [],
            )
            .unwrap(),
            1
        );
        Some((200, ack.to_string()))
    }));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    for name in ["stale", "delivered", "gone", "refused"] {
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot(name),
            )))])
            .unwrap();
        if name != "delivered" {
            move_to_dead_letter(&store.conn, &format!("session:session:{name}"), Some(409));
        }
    }
    store
        .conn
        .execute("delete from sessions where id = 'session:gone'", [])
        .unwrap();
    for name in ["stale", "delivered"] {
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot(name),
            )))])
            .unwrap();
    }
    drop(store);
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(report["pruned_dead_letters"], 3, "{report}");
    assert_eq!(report["requeued_dead_letters"], 0);
    assert_eq!(report["sent"], 2);
    let status = json_output(&hub_command(&db, "status", ""));
    assert_eq!(status["dead_letters"], 1);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    let kept: String = conn
        .query_row(
            "select record_key from collector_upload_dead_letters",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, "session:session:refused");
}

#[test]
fn an_old_hub_without_ingest_capability_gets_plain_bodies_and_the_old_limit() {
    let temp = TempDir::new("old_hub_limit");
    let fake = fake_hub(Box::new(|body| {
        Some((200, json!({
        "protocol":1,"sequence":body["sequence"],"batch_id":body["batch_id"],"duplicate":false
    }).to_string()))
    }));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot("small"),
        )))])
        .unwrap();
    let name = ThreadName {
        harness: "codex".to_owned(),
        session_id: "large-name".to_owned(),
        thread_name: "x".repeat(49 * 1024 * 1024),
    };
    // Keep the large payload outside session apply and its FTS indexing.
    hub_client::enqueue(&store.conn, Record::ThreadName(name), "now").unwrap();
    drop(store);
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(report["sent"], 1);
    assert_eq!(report["dead_lettered"], 1);
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].is_object(), "old hub must receive plain JSON");
    drop(bodies);
    let wire = fake.wire.lock().unwrap();
    assert_eq!(wire.len(), 1);
    assert_eq!(
        wire[0].content_encoding, None,
        "old hub must not receive Content-Encoding"
    );
    assert!(
        wire[0].plain_json,
        "old hub must receive raw JSON bytes, not zstd"
    );
    drop(wire);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    assert_eq!(
        conn.query_row(
            "select count(*) from collector_upload_dead_letters where http_status is null",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    let repeat = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(repeat["requeued_dead_letters"], 0, "{repeat}");
}

#[test]
fn hub_decodes_zstd_ingest_within_its_decoded_limit() {
    let temp = TempDir::new("zstd_ingest");
    let hub = start(&temp);
    let verify: Value = ureq::get(format!("{}/v1/verify", hub.url))
        .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
        .call()
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    assert_eq!(verify["protocol"], 1);
    assert_eq!(verify["contract_version"], 2);
    assert_eq!(verify["ingest"]["content_encodings"], json!(["zstd"]));
    let limit = verify["ingest"]["max_decoded_bytes"].as_u64().unwrap() as usize;
    let body =
        json!({"protocol":1,"sequence":1,"batch_id":"compressed","records":[record("compressed")]})
            .to_string();
    let payload = zstd::bulk::compress(body.as_bytes(), 3).unwrap();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    for duplicate in [false, true] {
        let mut response = agent
            .post(format!("{}/v1/ingest", hub.url))
            .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
            .header("Content-Encoding", "ZsTd")
            .send(payload.as_slice())
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.body_mut().read_json::<Value>().unwrap()["duplicate"],
            duplicate
        );
    }
    let before = hub_rows(&temp, "select count(*) from hub_received_batches");
    for (encoding, bytes, status, code) in [
        (
            "zstd",
            {
                let mut bomb = zstd::bulk::compress(&vec![0; limit + 1], 3).unwrap();
                // A bounded decoder must stop at limit + 1. Reading to EOF
                // encounters this invalid next frame and returns 400 instead.
                bomb.extend_from_slice(b"invalid trailing zstd frame");
                bomb
            },
            413,
            "record_rejected",
        ),
        ("zstd", b"corrupt frame".to_vec(), 400, "invalid_batch"),
        ("gzip", b"{}".to_vec(), 415, "request"),
    ] {
        let mut response = agent
            .post(format!("{}/v1/ingest", hub.url))
            .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
            .header("Content-Encoding", encoding)
            .send(bytes.as_slice())
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.body_mut().read_json::<Value>().unwrap()["code"],
            code
        );
        assert_eq!(
            hub_rows(&temp, "select count(*) from hub_received_batches"),
            before
        );
        assert!(ureq::get(format!("{}/v1/health", hub.url)).call().is_ok());
    }
    // A protocol-1 plain upload is the old collector's exact wire format.
    assert_eq!(
        upload(&hub, MACHINE_A_TOKEN, 2, "plain", vec![record("plain")]).unwrap()["duplicate"],
        false
    );
}

// The first proxy connection holds the hub's ingest gate before forwarding
// its body. The second event proves another real sync reached that gate.
#[test]
fn overlapping_sync_runs_wait_before_sending_large_bodies() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    let temp = TempDir::new("overlap_sync");
    let other = TempDir::new("overlap_sync_b");
    let hub = start(&temp);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    let address = hub.url.trim_start_matches("http://").to_owned();
    let (events, arrived) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Arc::new(std::sync::Mutex::new(released));
    let count = Arc::new(AtomicUsize::new(0));
    let proxy = thread::spawn(move || {
        let mut workers = Vec::new();
        // Each sync performs one verify and one ingest; the hub closes responses.
        for _ in 0..4 {
            let (socket, _) = listener.accept().unwrap();
            let address = address.clone();
            let events = events.clone();
            let released = released.clone();
            let count = count.clone();
            workers.push(thread::spawn(move || {
                let mut client = BufReader::new(socket);
                client
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    client.read_line(&mut line).unwrap();
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let ingest = head.starts_with("POST /v1/ingest ");
                let expecting = head.to_ascii_lowercase().contains("expect: 100-continue");
                if ingest && !expecting {
                    head.truncate(head.len() - 2);
                    head.push_str("Expect: 100-continue\r\n\r\n");
                }
                let length: u64 = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut upstream = BufReader::new(std::net::TcpStream::connect(address).unwrap());
                upstream
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                upstream.get_mut().write_all(head.as_bytes()).unwrap();
                if ingest {
                    let index = count.fetch_add(1, Ordering::SeqCst);
                    if index == 1 {
                        events.send(1).unwrap();
                    }
                    let mut interim = String::new();
                    loop {
                        let mut line = String::new();
                        upstream.read_line(&mut line).unwrap();
                        interim.push_str(&line);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    if interim.starts_with("HTTP/1.1 100") {
                        if expecting {
                            // Caddy can forward a second 100 with its Server header after
                            // its own bare interim response. Both remain informational.
                            client
                                .get_mut()
                                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                                .unwrap();
                            let decorated =
                                interim.replacen("\r\n\r\n", "\r\nServer: Caddy\r\n\r\n", 1);
                            // Split inside the header to exercise socket fragmentation.
                            let split = decorated.find("Caddy").unwrap() + 2;
                            client
                                .get_mut()
                                .write_all(&decorated.as_bytes()[..split])
                                .unwrap();
                            client
                                .get_mut()
                                .write_all(&decorated.as_bytes()[split..])
                                .unwrap();
                        }
                        if index == 0 {
                            events.send(0).unwrap();
                            released
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(10))
                                .unwrap();
                        }
                        std::io::copy(&mut client.by_ref().take(length), upstream.get_mut())
                            .unwrap();
                    } else {
                        client.get_mut().write_all(interim.as_bytes()).unwrap();
                    }
                }
                std::io::copy(&mut upstream, client.get_mut()).ok();
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
    });
    let db_a = paired_database(&temp, &proxy_url);
    let db_b = other.path().join("local.sqlite");
    {
        let store = Store::open(&db_b, OwnerMode::Standalone).unwrap();
        store
            .conn
            .execute(
                "update app_metadata set value='machine-b' where key='machine_id'",
                [],
            )
            .unwrap();
    }
    hub_client::enable_for_collection(&db_b, OwnerMode::Standalone, &proxy_url).unwrap();
    let mut large = sample_snapshot("overlap-large");
    let mut random = 0x201u64;
    large.tool_calls[0].output_preview = (0..12 * 1024 * 1024)
        .map(|_| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            char::from(b'!' + (random % 90) as u8)
        })
        .collect();
    let expected_bytes = large.tool_calls[0].output_preview.len() as i64;
    Store::open(&db_a, OwnerMode::Standalone)
        .unwrap()
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            large,
        )))])
        .unwrap();
    Store::open(&db_b, OwnerMode::Standalone)
        .unwrap()
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot("overlap-small"),
        )))])
        .unwrap();
    let first_db = db_a.clone();
    let first = thread::spawn(move || hub_command(&first_db, "sync", MACHINE_A_TOKEN));
    assert_eq!(arrived.recv_timeout(Duration::from_secs(20)).unwrap(), 0);
    let second_db = db_b.clone();
    let second = thread::spawn(move || hub_command(&second_db, "sync", MACHINE_B_TOKEN));
    assert_eq!(arrived.recv_timeout(Duration::from_secs(20)).unwrap(), 1);
    // Leave the first admitted while the hub handles the second request head.
    thread::sleep(Duration::from_millis(250));
    let started = Instant::now();
    assert!(ureq::get(format!("{}/v1/health", hub.url)).call().is_ok());
    assert_eq!(session_count(&hub, "machine-b"), 0);
    assert!(started.elapsed() < Duration::from_secs(2));
    release.send(()).unwrap();
    let a = first.join().unwrap();
    let b = second.join().unwrap();
    proxy.join().unwrap();
    assert_eq!(json_output(&a)["pending"], 0);
    assert_eq!(json_output(&b)["pending"], 0);
    assert_eq!(
        hub_rows(
            &temp,
            "select length(cast(output_preview as blob)) from tool_calls"
        ),
        expected_bytes
    );
    assert_eq!(session_count(&hub, "machine-b"), 1);
    for db in [&db_a, &db_b] {
        assert_eq!(
            local_count(
                db,
                "select count(*) from app_metadata where key='hub.inflight_transport_failures'"
            ),
            0
        );
    }
}

#[test]
fn an_in_progress_ingest_refuses_another_body_without_starving_queries() {
    use std::io::{BufRead, BufReader, Write};
    let temp = TempDir::new("ingest_admission");
    let hub = start_with(&temp, json!({"request_timeout_seconds":1}));
    let address = hub.url.trim_start_matches("http://");
    let connect = |size| {
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(stream, "POST /v1/ingest HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {MACHINE_A_TOKEN}\r\nContent-Length: {size}\r\nExpect: 100-continue\r\n\r\n").unwrap();
        BufReader::new(stream)
    };
    let mut first = connect(10);
    let mut line = String::new();
    first.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 100 Continue\r\n");
    line.clear();
    first.read_line(&mut line).unwrap();
    assert_eq!(line, "\r\n");
    let mut producer = first.get_ref().try_clone().unwrap();
    let progress = thread::spawn(move || {
        for _ in 0..6 {
            producer.write_all(b" ").unwrap();
            thread::sleep(Duration::from_millis(500));
        }
    });
    // The body is progressing, but remains incomplete. The gate must already cover its allocation/read.
    // A second 64 MiB declaration gets 503 before 100 Continue or buffering.
    let waiting = Instant::now();
    let mut second = connect(64 * 1024 * 1024);
    line.clear();
    second.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 503"), "{line}");
    assert!(waiting.elapsed() >= Duration::from_secs(2));
    let started = Instant::now();
    assert!(ureq::get(format!("{}/v1/health", hub.url)).call().is_ok());
    assert_eq!(session_count(&hub, "machine-a"), 0);
    assert!(started.elapsed() < Duration::from_secs(2));
    progress.join().unwrap();
    line.clear();
    first.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 408"), "{line}");
    // A stalled accepted body still times out and releases admission.
    assert!(
        upload(
            &hub,
            MACHINE_A_TOKEN,
            1,
            "after-timeout",
            vec![record("after-timeout")]
        )
        .is_ok()
    );
}

fn status_record(path: &str, status: &str) -> Envelope {
    Envelope::new(Record::SourceStatus(SourceStatus {
        harness: "codex".to_owned(),
        path: path.to_owned(),
        environment: Some("windows".to_owned()),
        status: status.to_owned(),
        state: if status == "missing" {
            "missing"
        } else {
            "active"
        }
        .to_owned(),
        message: None,
    }))
}

fn thread_name(session: &str, name: &str) -> Envelope {
    Envelope::new(Record::ThreadName(ThreadName {
        harness: "codex".to_owned(),
        session_id: session.to_owned(),
        thread_name: name.to_owned(),
    }))
}

fn outbox_keys(store: &Store) -> Vec<Option<String>> {
    let mut statement = store
        .conn
        .prepare("select record_key from collector_upload_outbox order by id")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn outbox_queues_only_changes_and_coalesces_unsent_state_per_source() {
    let temp = TempDir::new("hub_outbox_changes");
    let db = paired_database(&temp, "http://127.0.0.1:9");
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let path = "C:\\synthetic\\status-only.jsonl";
    // Every scan reports every source; unchanged state is queued once.
    for _ in 0..3 {
        store
            .apply(vec![
                status_record(path, "available"),
                thread_name("named", "Stable title"),
            ])
            .unwrap();
    }
    assert_eq!(hub_client::pending(&store.conn).unwrap(), 2);
    // A newer state replaces the unsent older state of the same source.
    store.apply(vec![status_record(path, "missing")]).unwrap();
    store.apply(vec![thread_name("named", "Renamed")]).unwrap();
    let mut first = sample_snapshot("coalesced");
    first.session.title = Some("First".to_owned());
    let mut second = sample_snapshot("coalesced");
    second.session.title = Some("Second".to_owned());
    second.source.size = 200;
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            first,
        )))])
        .unwrap();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            second,
        )))])
        .unwrap();
    let keys = outbox_keys(&store);
    assert_eq!(keys.len(), 3, "{keys:?}");
    let queued: Vec<String> = {
        let mut statement = store
            .conn
            .prepare("select record_json from collector_upload_outbox order by id")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert!(queued[0].contains("\"missing\""));
    assert!(queued[1].contains("Renamed"));
    assert_eq!(queued[2], hub_client::SESSION_REF);
    let rebuilt = codex_sessions_collector::hub_snapshot::build(
        &store.conn,
        "session:coalesced",
        codex_sessions_collector::hub_snapshot::Children::Include,
    )
    .unwrap()
    .unwrap();
    assert_eq!(rebuilt.session.title.as_deref(), Some("Second"));
}

#[test]
fn sync_delivers_full_batches_and_hub_disable_stops_queuing() {
    let temp = TempDir::new("hub_batches");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let records: Vec<Envelope> = (0..300)
            .map(|index| {
                Envelope::new(Record::SessionSnapshot(Box::new(sample_snapshot(
                    &format!("batched-{index}"),
                ))))
            })
            .collect();
        store.apply(records).unwrap();
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 300);
    }
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(
        (
            report["sent"].as_u64(),
            report["batches"].as_u64(),
            report["pending"].as_i64(),
            report["last_sequence"].as_i64()
        ),
        (Some(300), Some(3), Some(0), Some(3))
    );
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 300);
    assert_eq!(
        hub_rows(&temp, "select count(*) from hub_received_batches"),
        3
    );

    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot("before-disable"),
            )))])
            .unwrap();
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 1);
    }
    let disabled = json_output(&hub_command(&db, "disable", ""));
    assert_eq!(
        (disabled["enabled"].as_bool(), disabled["cleared"].as_i64()),
        (Some(false), Some(1))
    );
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot("after-disable"),
            )))])
            .unwrap();
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 0);
    }
    let status = json_output(&hub_command(&db, "status", ""));
    assert_eq!(status["delivery"]["enabled"], false);
    assert_eq!(status["pending"], 0);
    assert!(!hub_command(&db, "sync", MACHINE_A_TOKEN).status.success());
}

#[test]
fn rejected_multi_record_batch_accounts_for_recovery_write() {
    use codex_sessions_collector::store::write_budget::WriteHoldScope;
    let temp = TempDir::new("hub_rejection_hold");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot("rejection-hold-good"),
        )))])
        .unwrap();
    store.conn.execute(
        "insert into collector_upload_outbox(record_json, created_at_utc) values (?, 'now')",
        [json!({"contract":"codex-sessions-viewer.ingest","version":999,"kind":"thread_name","record":{}}).to_string()],
    ).unwrap();
    drop(store);
    let recovery = WriteHoldScope::for_phase("hub_rejection");
    #[cfg(debug_assertions)]
    let audit = codex_sessions_collector::store::write_budget::audit::WriteAudit::start();
    let report = hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    #[cfg(debug_assertions)]
    audit.assert_complete();
    assert_eq!(
        (report.sent, report.dead_lettered, report.pending),
        (1, 1, 0)
    );
    let hold = recovery.report();
    assert_eq!(
        hold.transactions, 1,
        "the rejected multi-record batch must release its persisted inflight state through the measured owner"
    );
    assert_eq!(hold.max_phase.as_deref(), Some("hub_rejection"));
    assert!(hold.max_ms > 0.0);
    #[cfg(debug_assertions)]
    {
        assert!(audit.report().commits > 0);
        audit.assert_complete();
    }
}

#[test]
fn rejected_record_moves_to_dead_letters_without_blocking_the_queue() {
    let temp = TempDir::new("hub_dead_letter");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot("before-poison"),
            )))])
            .unwrap();
        // A record this collector queued but the hub can never accept.
        store
            .conn
            .execute(
                "insert into collector_upload_outbox(record_json, created_at_utc) values (?, 'now')",
                [json!({"contract":"codex-sessions-viewer.ingest","version":999,"kind":"thread_name","record":{}}).to_string()],
            )
            .unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot("after-poison"),
            )))])
            .unwrap();
    }
    // Wrong credential: a transient failure that keeps every record queued
    // and reports the hub's reason without echoing the credential.
    let denied = hub_command(&db, "sync", "wrong-token-that-must-not-be-echoed");
    assert!(!denied.status.success());
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(stderr.contains("HTTP 401"), "{stderr}");
    assert!(stderr.contains("invalid machine credential"), "{stderr}");
    assert!(!stderr.contains("wrong-token-that-must-not-be-echoed"));
    let status = json_output(&hub_command(&db, "status", ""));
    assert_eq!(
        (status["pending"].as_i64(), status["dead_letters"].as_i64()),
        (Some(3), Some(0))
    );

    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(
        (
            report["sent"].as_u64(),
            report["dead_lettered"].as_u64(),
            report["pending"].as_i64()
        ),
        (Some(2), Some(1), Some(0))
    );
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 2);
    let status = json_output(&hub_command(&db, "status", ""));
    assert_eq!(status["dead_letters"], 1);
    let rejected = &status["recent_dead_letters"][0];
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("unsupported contract version"),
        "{rejected}"
    );
    assert_eq!(rejected["http_status"], 400);
    assert!(!status.to_string().contains(MACHINE_A_TOKEN));
}

#[test]
fn hub_resync_continues_after_a_restored_local_database() {
    let temp = TempDir::new("hub_resync");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let queue = |session: &str| {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot(session),
            )))])
            .unwrap();
    };
    queue("first");
    json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    // Restoring an older backup rewinds the local sequence.
    Store::open(&db, OwnerMode::Standalone)
        .unwrap()
        .conn
        .execute("update collector_hub_state set last_sequence = 0", [])
        .unwrap();
    queue("second");
    let conflict = hub_command(&db, "sync", MACHINE_A_TOKEN);
    assert!(!conflict.status.success());
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("hub resync"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );
    let resync = json_output(&hub_command(&db, "resync", MACHINE_A_TOKEN));
    assert_eq!(
        (
            resync["previous_sequence"].as_i64(),
            resync["last_sequence"].as_i64(),
            resync["pending"].as_i64()
        ),
        (Some(0), Some(1), Some(1))
    );
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(
        (report["sent"].as_u64(), report["last_sequence"].as_i64()),
        (Some(1), Some(2))
    );
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 2);
}

#[test]
fn failed_ingest_leaves_neither_records_nor_a_consumed_sequence() {
    let temp = TempDir::new("hub_atomic_ingest");
    let hub = start(&temp);
    upload(
        &hub,
        MACHINE_A_TOKEN,
        1,
        "reused-batch",
        vec![record("first")],
    )
    .unwrap();
    // The batch ID was already used by sequence 1, so this batch fails.
    let failed = upload(
        &hub,
        MACHINE_A_TOKEN,
        2,
        "reused-batch",
        vec![record("second")],
    );
    assert!(failed.is_err());
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 1);
    assert_eq!(
        hub_rows(&temp, "select count(*) from hub_received_batches"),
        1
    );
    assert!(
        upload(
            &hub,
            MACHINE_A_TOKEN,
            2,
            "fresh-batch",
            vec![record("second")]
        )
        .is_ok()
    );
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 2);
}

#[test]
fn slow_or_oversized_requests_do_not_block_the_hub() {
    use std::io::{Read, Write};
    let temp = TempDir::new("hub_slow_client");
    let hub = start_with(&temp, json!({"request_timeout_seconds": 1}));
    let address = hub.url.trim_start_matches("http://").to_owned();
    // A client that announces a body and then stops sending.
    let mut slow = std::net::TcpStream::connect(&address).unwrap();
    slow.write_all(
        format!(
            "POST /v1/ingest HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {MACHINE_A_TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n{{"
        )
        .as_bytes(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(100));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .into();
    let started = Instant::now();
    assert!(agent.get(format!("{}/v1/health", hub.url)).call().is_ok());
    assert!(started.elapsed() < Duration::from_secs(2));
    // The stalled request is closed by the socket read timeout.
    slow.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut response = String::new();
    let _ = slow.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 408"), "{response:?}");

    // An oversized body is refused from its declared length, unread.
    let mut large = std::net::TcpStream::connect(&address).unwrap();
    large
        .write_all(
            format!(
                "POST /v1/ingest HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {MACHINE_A_TOKEN}\r\nContent-Length: {}\r\n\r\n",
                80 * 1024 * 1024
            )
            .as_bytes(),
        )
        .unwrap();
    large
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut response = String::new();
    let _ = large.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 413"), "{response:?}");
    // Unauthenticated bodies are never read.
    let mut anonymous = std::net::TcpStream::connect(&address).unwrap();
    anonymous
        .write_all(b"POST /v1/ingest HTTP/1.1\r\nHost: hub\r\nContent-Length: 1000000\r\n\r\n")
        .unwrap();
    anonymous
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut response = String::new();
    let _ = anonymous.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 401"), "{response:?}");
}

/// The ingest reply of a stand-in hub or proxy; `None` closes the connection
/// without a response.
type IngestReply = Box<dyn FnMut(&Value) -> Option<(u16, String)> + Send>;

/// A stand-in for a hub behind a proxy: it answers the compatibility check
/// like machine-a's hub and lets the test choose every ingest reply. It
/// records each ingest body.
struct FakeHub {
    url: String,
    bodies: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    wire: std::sync::Arc<std::sync::Mutex<Vec<CapturedUpload>>>,
}

struct CapturedUpload {
    content_encoding: Option<String>,
    plain_json: bool,
    raw_body: Vec<u8>,
}

fn fake_hub(reply: IngestReply) -> FakeHub {
    fake_hub_contract(codex_sessions_collector::contract::CONTRACT_VERSION, reply)
}

fn fake_hub_contract(contract_version: u32, mut reply: IngestReply) -> FakeHub {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let wire = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_wire = wire.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let path = request_line.split(' ').nth(1).unwrap_or("").to_owned();
            let mut length = 0usize;
            let mut encoding = None;
            let mut expect_continue = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    } else if name.eq_ignore_ascii_case("expect") {
                        expect_continue = value.trim().eq_ignore_ascii_case("100-continue");
                    } else if name.eq_ignore_ascii_case("content-encoding") {
                        encoding = Some(value.trim().to_owned());
                    }
                }
            }
            if expect_continue {
                stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            }
            let mut body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
            let (status, text) = if path == "/v1/verify" {
                (
                    200,
                    json!({
                        "protocol": codex_sessions_collector::hub_server::HUB_PROTOCOL_VERSION,
                        "schema_version": codex_sessions_collector::store::schema::SUPPORTED_SCHEMA_VERSION,
                        "contract": codex_sessions_collector::contract::CONTRACT_NAME,
                        "contract_version": contract_version,
                        "machine_id": "machine-a",
                        "high_water": 0
                    })
                    .to_string(),
                )
            } else {
                let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let plain_json = body.first() == Some(&b'{') && value.is_object();
                seen_wire.lock().unwrap().push(CapturedUpload {
                    content_encoding: encoding.clone(),
                    plain_json,
                    raw_body: body,
                });
                seen.lock().unwrap().push(value.clone());
                if encoding.is_some() || !plain_json {
                    // This old peer neither advertises nor accepts compression.
                    (415, json!({"code":"request","error":"old hub requires plain JSON without Content-Encoding"}).to_string())
                } else {
                    match reply(&value) {
                        Some(answer) => answer,
                        None => continue,
                    }
                }
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    FakeHub { url, bodies, wire }
}

#[test]
fn old_or_future_peer_contract_refusal_keeps_queued_and_inflight_bytes() {
    for version in [1, 3] {
        let temp = TempDir::new("peer_contract_mismatch");
        let fake = fake_hub_contract(
            version,
            Box::new(|_| panic!("mismatched peers must not receive uploads")),
        );
        let db = paired_database(&temp, &fake.url);
        queue_sessions(&db, &["queued", "inflight"]);
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store.conn.execute("update collector_hub_state set inflight_batch_id='retained-batch', inflight_last_id=(select min(id) from collector_upload_outbox) where id=1", []).unwrap();
        let snapshot = || {
            let mut statement = store
                .conn
                .prepare("select id,record_json from collector_upload_outbox order by id")
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        };
        let before = snapshot();
        let failure =
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap_err();
        assert_eq!(
            failure,
            "hub protocol, schema, contract, or machine identity differs from this collector release"
        );
        assert_eq!(snapshot(), before);
        assert_eq!(
            store
                .conn
                .query_row(
                    "select inflight_batch_id from collector_hub_state",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "retained-batch"
        );
    }
}

fn acknowledge(body: &Value) -> (u16, String) {
    (
        200,
        json!({"protocol": 1, "sequence": body["sequence"], "batch_id": body["batch_id"], "duplicate": false})
            .to_string(),
    )
}

fn queue_sessions(db: &std::path::Path, names: &[&str]) {
    let store = Store::open(db, OwnerMode::Standalone).unwrap();
    store
        .apply(
            names
                .iter()
                .map(|name| Envelope::new(Record::SessionSnapshot(Box::new(sample_snapshot(name)))))
                .collect(),
        )
        .unwrap();
}

fn local_count(db: &std::path::Path, sql: &str) -> i64 {
    Store::open(db, OwnerMode::Standalone)
        .unwrap()
        .conn
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

#[test]
fn http_errors_without_a_hub_rejection_code_keep_records_queued() {
    let replies = [
        (400, "<html><body>400 Bad Request</body></html>".to_owned()),
        (
            413,
            "<html><body>413 Request Entity Too Large</body></html>".to_owned(),
        ),
        (409, "{}".to_owned()),
        (
            400,
            json!({"error":"cannot read request","code":"request"}).to_string(),
        ),
    ];
    for (index, (status, text)) in replies.into_iter().enumerate() {
        let temp = TempDir::new(&format!("hub_proxy_error_{index}"));
        let fake = fake_hub(Box::new(move |_| Some((status, text.clone()))));
        let db = paired_database(&temp, &fake.url);
        queue_sessions(&db, &["proxied-a", "proxied-b"]);
        let result = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN);
        assert!(result.is_err(), "HTTP {status}: {result:?}");
        assert_eq!(
            (
                local_count(&db, "select count(*) from collector_upload_outbox"),
                local_count(&db, "select count(*) from collector_upload_dead_letters")
            ),
            (2, 0),
            "HTTP {status}"
        );
    }
}

#[test]
fn a_body_cut_off_by_the_client_is_a_transient_failure() {
    use std::io::{Read, Write};
    let temp = TempDir::new("hub_truncated_body");
    let hub = start(&temp);
    let address = hub.url.trim_start_matches("http://").to_owned();
    let mut client = std::net::TcpStream::connect(&address).unwrap();
    client
        .write_all(
            format!(
                "POST /v1/ingest HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {MACHINE_A_TOKEN}\r\nContent-Length: 1000\r\n\r\n{{\"protocol\""
            )
            .as_bytes(),
        )
        .unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut response = String::new();
    let _ = client.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 408"), "{response:?}");
    assert!(!response.contains("record_rejected"), "{response:?}");
}

#[test]
fn a_restored_local_database_cannot_acknowledge_a_batch_the_hub_never_stored() {
    let temp = TempDir::new("hub_restored_batch_id");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let backup = temp.path().join("backup.sqlite");
    Store::open(&db, OwnerMode::Standalone)
        .unwrap()
        .conn
        .execute("vacuum into ?", [backup.to_str().unwrap()])
        .unwrap();
    queue_sessions(&db, &["before-restore"]);
    let first = hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(first.sent, 1);
    // Restoring the backup rewinds the queue: the next record reuses the
    // first outbox row ID at the same sequence.
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", db.display()));
    }
    std::fs::copy(&backup, &db).unwrap();
    queue_sessions(&db, &["after-restore"]);
    let second = hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN);
    assert!(
        second
            .as_ref()
            .is_err_and(|error| error.contains("hub resync")),
        "{second:?}"
    );
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_outbox"),
        1
    );
    hub_client::resync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    let delivered =
        hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(delivered.sent, 1);
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 2);
}

#[test]
fn busy_uploads_retry_the_same_batch_without_transport_failure_or_halving() {
    let temp = TempDir::new("busy_retry");
    let mut attempts = 0;
    let fake = fake_hub(Box::new(move |body| {
        attempts += 1;
        if attempts <= 2 {
            Some((
                503,
                json!({"code":"busy","error":"synthetic admission wait exhausted"}).to_string(),
            ))
        } else {
            Some(acknowledge(body))
        }
    }));
    let db = paired_database(&temp, &fake.url);
    queue_sessions(&db, &["busy-a", "busy-b", "busy-c", "busy-d"]);
    let result = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN);
    assert!(result.is_ok(), "{result:?}");
    let report = result.unwrap();
    assert_eq!((report.sent, report.batches, report.pending), (4, 1, 0));
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(bodies.iter().all(|body| body == &bodies[0]));
    assert_eq!(
        local_count(
            &db,
            "select count(*) from app_metadata where key='hub.inflight_transport_failures'"
        ),
        0
    );
}

#[test]
fn busy_exhaustion_retains_queue_identity_size_and_transport_failure_count() {
    let temp = TempDir::new("busy_exhaust");
    let mut first = true;
    let fake = fake_hub(Box::new(move |_| {
        if first {
            first = false;
            return None;
        }
        Some((
            503,
            json!({"code":"busy","error":"synthetic busy exhaustion"}).to_string(),
        ))
    }));
    let db = paired_database(&temp, &fake.url);
    queue_sessions(&db, &["busy-a", "busy-b", "busy-c", "busy-d"]);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    // Establish an in-flight batch and one real transport failure first.
    // Misclassifying the following busy response would shrink that batch.
    assert!(hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).is_err());
    fake.bodies.lock().unwrap().clear();
    let before: Vec<(i64, String)> = conn
        .prepare("select id,record_json from collector_upload_outbox order by id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for _ in 0..2 {
        let started = Instant::now();
        let error =
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap_err();
        assert!(
            error.contains("HTTP 503")
                && error.contains("synthetic busy exhaustion")
                && error.contains("remain queued"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let after: Vec<(i64, String)> = conn
            .prepare("select id,record_json from collector_upload_outbox order by id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(before, after);
        let failures: String = conn
            .query_row(
                "select value from app_metadata where key='hub.inflight_transport_failures'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(failures, "1");
        let last: i64 = conn
            .query_row(
                "select inflight_last_id from collector_hub_state where id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(last, before.last().unwrap().0);
    }
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 8, "four attempts per sync, then stop");
    assert!(bodies.iter().all(|body| body == &bodies[0]));
    assert_eq!(bodies[0]["records"].as_array().unwrap().len(), before.len());
    assert_eq!(
        local_count(&db, "select last_sequence from collector_hub_state"),
        0
    );
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_dead_letters"),
        0
    );
}

/// Synthetic only: ~56 MiB of retained tool output per session, never a live DB.
#[test]
#[ignore = "large synthetic hold-budget measurement; run serially with timings enabled"]
fn three_56_mib_dead_letters_rebuild_within_the_write_hold_budget() {
    use codex_sessions_collector::store::write_budget::WriteHoldScope;
    let temp = TempDir::new("rebuild_56mib");
    let hub = start(&temp);
    let original = paired_database(&temp, &hub.url);
    let store = Store::open(&original, OwnerMode::Standalone).unwrap();
    for name in ["large-a", "large-b", "large-c"] {
        let mut snapshot = sample_snapshot(name);
        let tool = snapshot.tool_calls[0].clone();
        // Incompressible text: the outbox stores large records compressed.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        snapshot.tool_calls = (0..13_600)
            .map(|index| {
                let mut tool = tool.clone();
                tool.tool_index = index;
                let noise: String = (0..4096)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        alphabet[(state % 64) as usize] as char
                    })
                    .collect();
                tool.output_preview = format!("tool {index}: {noise}");
                tool
            })
            .collect();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                snapshot,
            )))])
            .unwrap();
        move_to_dead_letter(&store.conn, &format!("session:session:{name}"), None);
    }
    // Current snapshots are rebuilt from these stored tool outputs.
    let sizes: Vec<i64>=store.conn.prepare("select sum(length(cast(output_preview as blob))) from tool_calls group by session_id order by session_id").unwrap()
        .query_map([],|r| r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(sizes.len(), 3);
    assert!(
        sizes
            .iter()
            .all(|s| (55 * 1024 * 1024..58 * 1024 * 1024).contains(s)),
        "{sizes:?}"
    );
    let copy = temp.path().join("scratch-copy.sqlite");
    store
        .conn
        .execute("vacuum into ?", [copy.to_str().unwrap()])
        .unwrap();
    drop(store);
    let holds = WriteHoldScope::for_phase("hub_reconcile");
    let report = hub_client::sync(&copy, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    let hold = holds.report();
    eprintln!(
        "synthetic_reconciliation sizes={sizes:?} holds={}",
        serde_json::to_string(&hold).unwrap()
    );
    assert_eq!((report.requeued, report.pending), (3, 0));
    assert!(hold.transactions >= sizes.len() as u64);
    assert_eq!(hold.over_budget, 0, "{hold:?}");
    assert!(hold.max_ms <= 1000.0, "{hold:?}");
    assert_eq!(
        hub_rows(&temp, "select sum(tool_call_count) from sessions"),
        40_800
    );
    assert_eq!(
        local_count(&copy, "select count(*) from collector_upload_dead_letters"),
        0
    );
}

#[test]
fn interrupted_reconstruction_retains_the_letter_until_the_current_pair_is_durable() {
    use codex_sessions_collector::store::write_budget::WriteChunkScope;
    let temp = TempDir::new("rebuild_crash");
    let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let mut snapshot = sample_snapshot("interrupted");
    snapshot.messages[0].content_plain = "CURRENT".into();
    let path = snapshot.source.path.clone();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            snapshot,
        )))])
        .unwrap();
    move_to_dead_letter(&store.conn, "session:session:interrupted", None);
    store.apply(vec![status_record(&path, "missing")]).unwrap();
    {
        let _observer = WriteChunkScope::observe(|phase| {
            if phase == "hub_reconcile" {
                panic!("synthetic interruption after first durable queue chunk");
            }
        });
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN)
        }));
        assert!(interrupted.is_err());
    }
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_dead_letters"),
        1
    );
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_outbox"),
        2
    );
    // Crash recovery prunes the letter whose authoritative pair is already
    // queued, without rebuilding or ever sending its old payload.
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(
        (report.pruned, report.requeued, report.sent, report.pending),
        (1, 0, 2, 0)
    );
    let bodies = fake.bodies.lock().unwrap();
    let records = bodies[0]["records"].as_array().unwrap();
    assert_eq!(
        records[0]["record"]["messages"][0]["content_plain"],
        "CURRENT"
    );
    assert_eq!(records[1]["kind"], "source_status");
    assert_eq!(records[1]["record"]["status"], "missing");
}

#[test]
fn interrupted_status_letter_reconstruction_rebuilds_every_identity_on_restart() {
    use codex_sessions_collector::store::write_budget::WriteChunkScope;
    let temp = TempDir::new("multi_crash");
    let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    // Two current sessions share one source path, so one status key covers both.
    let a = sample_snapshot("same-path-a");
    let mut b = sample_snapshot("same-path-b");
    b.source = a.source.clone();
    let path = a.source.path.clone();
    store
        .apply(vec![
            Envelope::new(Record::SessionSnapshot(Box::new(a))),
            Envelope::new(Record::SessionSnapshot(Box::new(b))),
        ])
        .unwrap();
    assert_eq!(local_count(&db, "select count(*) from sessions"), 2);
    store.apply(vec![status_record(&path, "missing")]).unwrap();
    let status_key = format!(
        "status:codex:{}",
        codex_sessions_collector::store::writer::source_status_id(&path)
    );
    move_to_dead_letter(&store.conn, &status_key, None);
    store
        .conn
        .execute("delete from collector_upload_outbox", [])
        .unwrap();
    {
        let _observer = WriteChunkScope::observe(|phase| {
            if phase == "hub_reconcile" {
                panic!("synthetic interruption after the first pair");
            }
        });
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN)
        }));
        assert!(interrupted.is_err());
    }
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_dead_letters"),
        1,
        "the letter stays until every identity is queued"
    );
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.pending, report.dead_lettered), (0, 0), "{report:?}");
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_dead_letters"),
        0
    );
    let bodies = fake.bodies.lock().unwrap();
    let mut snapshots: Vec<String> = bodies
        .iter()
        .flat_map(|body| body["records"].as_array().unwrap())
        .filter(|record| record["kind"] == "session_snapshot")
        .map(|record| {
            record["record"]["session"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    snapshots.sort();
    snapshots.dedup();
    assert_eq!(snapshots.len(), 2, "restart rebuilt only {snapshots:?}");
}

#[test]
fn dead_letter_reconstruction_yields_between_independent_letters() {
    use codex_sessions_collector::store::write_budget::{
        WriteBudget, WriteBudgetScope, WriteChunkScope,
    };
    let temp = TempDir::new("rebuild_gaps");
    let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    for name in ["gap-a", "gap-b", "gap-c"] {
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot(name),
            )))])
            .unwrap();
        move_to_dead_letter(&store.conn, &format!("session:session:{name}"), None);
    }
    let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let capture = observed.clone();
    let db_copy = db.clone();
    let mut remaining_letters = 3;
    let _observer = WriteChunkScope::observe(move |phase| {
        if phase == "hub_reconcile" {
            // A viewer can acquire SQLite's write lock at every boundary.
            codex_sessions_collector::store::connection::ensure().unwrap();
            let viewer = rusqlite::Connection::open(&db_copy).unwrap();
            viewer.busy_timeout(Duration::ZERO).unwrap();
            viewer.execute_batch("begin immediate; rollback").unwrap();
            let remaining: i64 = viewer
                .query_row(
                    "select count(*) from collector_upload_dead_letters",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            // Internal-unit observers run after the helper's wait, whereas
            // final-unit observers run immediately after COMMIT. Compare only
            // completed letters so callback placement cannot fake a short gap.
            if remaining < remaining_letters {
                capture.borrow_mut().push(Instant::now());
            }
            remaining_letters = remaining;
        }
    });
    let _budget = WriteBudgetScope::enter(WriteBudget {
        soft: Duration::ZERO,
        ..WriteBudget::default()
    });
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.requeued, report.pending), (3, 0));
    let observed = observed.borrow();
    assert!(
        observed.len() >= 3,
        "expected separate reconstruction chunks, got {}",
        observed.len()
    );
    for pair in observed.windows(2) {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(150));
    }
}

#[test]
fn repeated_transport_failures_shrink_the_inflight_batch_under_the_same_id() {
    let temp = TempDir::new("hub_shrink_inflight");
    let mut dropped = 0;
    let fake = fake_hub(Box::new(move |body| {
        if dropped < 2 {
            dropped += 1;
            return None;
        }
        Some(acknowledge(body))
    }));
    let db = paired_database(&temp, &fake.url);
    let names: Vec<String> = (0..8).map(|index| format!("slow-{index}")).collect();
    queue_sessions(&db, &names.iter().map(String::as_str).collect::<Vec<_>>());
    for _ in 0..2 {
        assert!(hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).is_err());
    }
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.sent, report.pending), (8, 0));
    let bodies = fake.bodies.lock().unwrap();
    let sizes: Vec<usize> = bodies
        .iter()
        .map(|body| body["records"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, vec![8, 8, 4, 4], "{sizes:?}");
    // A retry keeps the persisted batch ID, also when it is shrunk.
    assert_eq!(bodies[0]["batch_id"], bodies[2]["batch_id"]);
    assert_eq!(bodies[0]["sequence"], bodies[2]["sequence"]);
    assert_ne!(bodies[2]["batch_id"], bodies[3]["batch_id"]);
}

#[test]
fn batches_are_bounded_by_utf8_bytes_not_characters() {
    let temp = TempDir::new("hub_utf8_budget");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    // Each name is 3 Mi characters but 9 MiB of UTF-8.
    let name = "\u{20ac}".repeat(3 * 1024 * 1024);
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![
                thread_name("wide-a", &name),
                thread_name("wide-b", &name),
            ])
            .unwrap();
    }
    let report = hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.sent, report.batches), (2, 2));
}

#[test]
fn busy_responses_do_not_stall_the_listener() {
    use std::io::{Read, Write};
    let temp = TempDir::new("hub_busy");
    let hub = start(&temp);
    let address = hub.url.trim_start_matches("http://").to_owned();
    // Fill every connection slot with a client that never finishes its head.
    let stalled: Vec<std::net::TcpStream> = (0..32)
        .map(|_| {
            let mut stream = std::net::TcpStream::connect(&address).unwrap();
            stream.write_all(b"GET /v1/health HTTP/1.1\r\n").unwrap();
            stream
        })
        .collect();
    thread::sleep(Duration::from_millis(300));
    // Clients that stay silent after connecting must not hold the listener.
    let started = Instant::now();
    let mut busy: Vec<std::net::TcpStream> = (0..6)
        .map(|_| std::net::TcpStream::connect(&address).unwrap())
        .collect();
    for stream in &mut busy {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut response = [0u8; 12];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"HTTP/1.1 503");
    }
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );
    drop(stalled);
}

#[test]
fn malformed_header_syntax_is_rejected() {
    use std::io::{Read, Write};
    let temp = TempDir::new("hub_header_syntax");
    let hub = start(&temp);
    let address = hub.url.trim_start_matches("http://").to_owned();
    for request in [
        "GET /v1/health HTTP/1.1\r\nHost : hub\r\n\r\n",
        "GET /v1/health HTTP/1.1\r\nHost: hub\r\n folded-continuation\r\n\r\n",
        "GET /v1/health HTTP/1.1\r\nHost: hub\r\nContent-Length: +0\r\n\r\n",
    ] {
        let mut stream = std::net::TcpStream::connect(&address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        assert!(
            response.starts_with("HTTP/1.1 400"),
            "{request:?}: {response:?}"
        );
    }
}

/// A session collected before pairing whose file was deleted reaches the hub
/// through `hub backfill`, rebuilt from the local rows, and is marked missing.
#[test]
fn backfill_delivers_a_stored_session_whose_file_is_gone() {
    let temp = TempDir::new("hub_backfill");
    let hub = start(&temp);
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = temp.path().join("local.sqlite");
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .conn
            .execute(
                "update app_metadata set value = 'machine-a' where key = 'machine_id'",
                [],
            )
            .unwrap();
    }
    let scan = || {
        let output = support::test_command(env!("CARGO_BIN_EXE_codex-sessions-collector"))
            .args(["codex", "scan", "--no-wsl-projects", "--standalone"])
            .arg(&db)
            .arg("--windows-root")
            .arg(&home)
            .args(["--wsl-root", ""])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    scan();
    std::fs::remove_file(support::day_folder(&home).join("rich_session.jsonl")).unwrap();
    scan();
    let refused = hub_command(&db, "backfill", MACHINE_A_TOKEN);
    assert_eq!(refused.status.code(), Some(3), "not paired yet");

    hub_client::enable_for_collection(&db, OwnerMode::Standalone, &hub.url).unwrap();
    // A compressed copy on disk is left to the next scan.
    let compressed = support::day_folder(&home).join("rich_session.jsonl.zst");
    std::fs::write(&compressed, b"not read by backfill").unwrap();
    let skipped = json_output(&hub_command(&db, "backfill", MACHINE_A_TOKEN));
    assert_eq!(
        (
            skipped["still_present"].as_i64(),
            skipped["queued"].as_i64()
        ),
        (Some(1), Some(0))
    );
    std::fs::remove_file(&compressed).unwrap();
    let report = json_output(&hub_command(&db, "backfill", MACHINE_A_TOKEN));
    assert_eq!(
        (report["candidates"].as_i64(), report["queued"].as_i64()),
        (Some(1), Some(1))
    );
    json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    // Every run queues the session again, even though the hub has it.
    let again = json_output(&hub_command(&db, "backfill", MACHINE_A_TOKEN));
    assert_eq!(
        (again["queued"].as_i64(), again["pending"].as_i64()),
        (Some(1), Some(2)),
        "{again}"
    );
    json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));

    let id = "session:parity-rich-001";
    codex_sessions_collector::store::connection::ensure().unwrap();
    let local = rusqlite::Connection::open(&db).unwrap();
    let digest = |conn: &rusqlite::Connection, sql: &str| -> String {
        conn.query_row(sql, [id], |row| row.get(0)).unwrap()
    };
    let messages = "select group_concat(message_index || '|' || author_type || '|' || content_plain || '|' || coalesce(token_total, ''), char(10)) from (select * from messages where session_id = ? order by message_index)";
    let tools = "select coalesce(group_concat(t.tool_index || '|' || t.tool_name || '|' || coalesce(m.message_index, ''), char(10)), '') from (select * from tool_calls where session_id = ?1 order by tool_index) t left join messages m on m.id = t.message_id";
    let usage = "select group_concat(source_record_ordinal || '|' || coalesce(total_tokens, '') || '|' || event_fingerprint, char(10)) from (select * from usage_events where session_row_id = ? order by source_record_ordinal)";
    let session = "select title || '|' || coalesce(working_directory_display, '') || '|' || models_used || '|' || coalesce(total_tokens, '') from sessions where id = ?";
    codex_sessions_collector::store::connection::ensure().unwrap();
    let remote = rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite")).unwrap();
    for sql in [messages, tools, usage, session] {
        assert_eq!(digest(&remote, sql), digest(&local, sql), "{sql}");
    }
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from messages where session_id = 'session:parity-rich-001'"
        ),
        12
    );
    let status: String = remote
        .query_row(
            "select scan_status from sessions where id = ?",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "missing");
}

#[test]
fn an_unchanged_snapshot_is_queued_once_as_a_small_reference() {
    let temp = TempDir::new("snapshot_dedupe");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let mut snapshot = sample_snapshot("dedupe");
    let tool = snapshot.tool_calls[0].clone();
    snapshot.tool_calls = (0..64)
        .map(|index| {
            let mut tool = tool.clone();
            tool.tool_index = index;
            tool.output_preview = format!("tool {index}: {}", "output line\n".repeat(200));
            tool
        })
        .collect();
    let envelope = |snapshot: &codex_sessions_collector::contract::SessionSnapshot| {
        Envelope::new(Record::SessionSnapshot(Box::new(snapshot.clone())))
    };
    let queued = |conn: &rusqlite::Connection| -> Vec<(i64, i64, Option<i64>)> {
        conn.prepare(
            "select id, length(record_json), json_extract(record_json, '$.bytes')
             from collector_upload_outbox where record_key = 'session:session:dedupe'",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    };
    let decoded = serde_json::to_vec(&envelope(&snapshot)).unwrap().len() as i64;
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store.apply(vec![envelope(&snapshot)]).unwrap();
        let first = queued(&store.conn);
        assert_eq!(first.len(), 1);
        assert!(decoded > 100_000);
        assert!(first[0].1 < 200, "{first:?} of {decoded}");
        assert_eq!(first[0].2, None);
        assert_eq!(
            store
                .conn
                .query_row("select record_json from collector_upload_outbox", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            hub_client::SESSION_REF
        );
        // The same snapshot again is neither rewritten nor queued twice.
        store.apply(vec![envelope(&snapshot)]).unwrap();
        assert_eq!(queued(&store.conn), first);
    }
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(report["pending"].as_i64(), Some(0), "{report}");
    assert_eq!(
        hub_rows(&temp, "select sum(tool_call_count) from sessions"),
        64
    );
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from tool_calls where output_preview like 'tool 63: output line%'"
        ),
        1
    );
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        // Delivered: an identical snapshot stays delivered.
        store.apply(vec![envelope(&snapshot)]).unwrap();
        assert!(queued(&store.conn).is_empty());
        // A changed snapshot is queued and delivered.
        snapshot.tool_calls.truncate(10);
        store.apply(vec![envelope(&snapshot)]).unwrap();
        assert_eq!(queued(&store.conn).len(), 1);
    }
    let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
    assert_eq!(report["pending"].as_i64(), Some(0), "{report}");
    assert_eq!(
        hub_rows(&temp, "select sum(tool_call_count) from sessions"),
        10
    );
    // Both reset paths clear the small digest so unchanged stored history can be queued.
    hub_client::resync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store.apply(vec![envelope(&snapshot)]).unwrap();
        assert_eq!(queued(&store.conn).len(), 1);
        assert!(queued(&store.conn)[0].1 < 200);
    }
    hub_client::disable(&db, OwnerMode::Standalone).unwrap();
    hub_client::enable_for_collection(&db, OwnerMode::Standalone, &hub.url).unwrap();
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store.apply(vec![envelope(&snapshot)]).unwrap();
        assert_eq!(queued(&store.conn).len(), 1);
        assert!(queued(&store.conn)[0].1 < 200);
    }
}

#[test]
fn a_legacy_packed_missing_session_is_pruned_instead_of_blocking_sync() {
    let temp = TempDir::new("undecodable_outbox");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    {
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                sample_snapshot("readable"),
            )))])
            .unwrap();
        store
            .conn
            .execute(
                "insert into collector_upload_outbox(record_json, created_at_utc, record_key)
                 values ('{\"outbox_encoding\":\"zstd-base64\",\"bytes\":10,\"data\":\"AAAA\"}', 'now', 'session:session:damaged')",
                [],
            )
            .unwrap();
    }
    let output = hub_command(&db, "sync", MACHINE_A_TOKEN);
    assert!(String::from_utf8_lossy(&output.stderr).contains("dropped 1 legacy packed rows"));
    let report = json_output(&output);
    assert_eq!(
        (
            report["sent"].as_u64(),
            report["pruned_dead_letters"].as_u64(),
            report["pending"].as_i64()
        ),
        (Some(1), Some(1), Some(0)),
        "{report}"
    );
    assert_eq!(hub_rows(&temp, "select count(*) from sessions"), 1);
}

#[test]
fn ten_ingests_between_syncs_queue_one_reference_and_send_the_latest_state() {
    let temp = TempDir::new("ten-ingests");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let mut snapshot = sample_snapshot("growing");
    let message = snapshot.messages[0].clone();
    for turn in 1..=10 {
        snapshot.messages = (0..turn)
            .map(|index| {
                let mut m = message.clone();
                m.index = index;
                m.content_plain = format!("turn {index}");
                m
            })
            .collect();
        snapshot.source.size = 100 + turn as u64;
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                snapshot.clone(),
            )))])
            .unwrap();
        assert_eq!(hub_client::pending(&store.conn).unwrap(), 1);
        let stored: String = store
            .conn
            .query_row("select record_json from collector_upload_outbox", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored, hub_client::SESSION_REF);
    }
    let expected = retained_replay_state(&store.conn, "growing");
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.sent, report.pending), (1, 0));
    codex_sessions_collector::store::connection::ensure().unwrap();
    let peer = rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite")).unwrap();
    support::assert_same(&expected, &retained_replay_state(&peer, "growing"));
}

#[test]
fn a_newer_state_ingested_during_an_ambiguous_retry_is_delivered() {
    let temp = TempDir::new("newer-retry");
    let real = start(&temp);
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = attempts.clone();
    let real_url = real.url.clone();
    let fake = fake_hub(Box::new(move |body| {
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return Some((
                500,
                json!({"error":"ambiguous transport failure"}).to_string(),
            ));
        }
        let ack: Value = ureq::post(format!("{real_url}/v1/ingest"))
            .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
            .send_json(body)
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        Some((200, ack.to_string()))
    }));
    let db = paired_database(&temp, &fake.url);
    queue_sessions(&db, &["retry-state"]);
    assert!(hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).is_err());
    let first = fake.bodies.lock().unwrap()[0].clone();
    let records = first["records"].as_array().unwrap().clone();
    upload(
        &real,
        MACHINE_A_TOKEN,
        1,
        first["batch_id"].as_str().unwrap(),
        records,
    )
    .unwrap();
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let mut newer = sample_snapshot("retry-state");
    newer.messages[0].content_plain = "NEWEST".into();
    newer.source.size += 1;
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            newer,
        )))])
        .unwrap();
    let queued: i64 = store
        .conn
        .query_row("select id from collector_upload_outbox", [], |r| r.get(0))
        .unwrap();
    let boundary: i64 = store
        .conn
        .query_row(
            "select inflight_last_id from collector_hub_state",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(queued > boundary);
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(
        (report.sent, report.pending, report.last_sequence),
        (1, 0, 2)
    );
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies[1]["batch_id"], first["batch_id"]);
    assert_eq!(bodies[1]["records"], json!([]));
    assert_eq!(
        bodies[2]["records"][0]["record"]["messages"][0]["content_plain"],
        "NEWEST"
    );
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = rusqlite::Connection::open(temp.path().join("hub-data/machine-a.sqlite")).unwrap();
    assert_eq!(
        conn.query_row("select content_plain from messages", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "NEWEST"
    );
}

#[test]
fn a_queued_session_deleted_or_merged_before_sync_does_not_block() {
    for inflight in [false, true] {
        let temp = TempDir::new("vanished-ref");
        let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
        let db = paired_database(&temp, &fake.url);
        queue_sessions(&db, &["deleted", "survivor"]);
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        if inflight {
            store.conn.execute("update collector_hub_state set inflight_batch_id='persisted',inflight_last_id=(select max(id) from collector_upload_outbox)",[]).unwrap();
        }
        store
            .conn
            .execute("delete from sessions where session_id='deleted'", [])
            .unwrap();
        drop(store);
        let report =
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
        assert_eq!((report.sent, report.pending), (1, 0));
        assert_eq!(report.pruned, usize::from(!inflight));
        let bodies = fake.bodies.lock().unwrap();
        assert_eq!(
            bodies[0]["records"][0]["record"]["session"]["session_id"],
            "survivor"
        );
        if inflight {
            assert_eq!(bodies[0]["batch_id"], "persisted");
        }
    }
    let temp = TempDir::new("merged-ref");
    let hub = start(&temp);
    let db = paired_database(&temp, &hub.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let mut anonymous = sample_snapshot("merged");
    anonymous.session.session_id = None;
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            anonymous,
        )))])
        .unwrap();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot("merged"),
        )))])
        .unwrap();
    assert_eq!(
        store
            .conn
            .query_row("select count(*) from sessions", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &hub.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.sent, report.pending), (1, 0));
    assert_eq!(report.pruned, 1);
    assert_eq!(session_count(&hub, "machine-a"), 1);
}

#[test]
fn a_refused_reference_is_kept_and_requeued_from_rows() {
    let temp = TempDir::new("refused-ref");
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = n.clone();
    let fake = fake_hub(Box::new(move |body| {
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Some((
                422,
                json!({"code":"record_rejected","error":"synthetic refusal"}).to_string(),
            ))
        } else {
            Some(acknowledge(body))
        }
    }));
    let db = paired_database(&temp, &fake.url);
    queue_sessions(&db, &["refused"]);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(report.dead_lettered, 1);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let letter: (String, i64, String) = store
        .conn
        .query_row(
            "select record_key,http_status,record_json from collector_upload_dead_letters",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        letter,
        (
            "session:session:refused".into(),
            422,
            hub_client::SESSION_REF.into()
        )
    );
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot("refused"),
        )))])
        .unwrap();
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.sent, report.pending), (1, 0));
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_dead_letters"),
        0
    );
}

fn legacy_packed() -> String {
    r#"{"outbox_encoding":"zstd-base64","bytes":9999999999,"data":"not base64"}"#.to_owned()
}

/// Build the historical schema from the real migration prefix, retaining the
/// populated fixture's old columns and exact queue/hash bytes. No later objects
/// or receipts can survive just because a new migration was added.
fn previous_schema_fixture(store: Store, version: i64) -> Store {
    use codex_sessions_collector::store::schema::{self, SUPPORTED_SCHEMA_VERSION};
    use rusqlite::config::DbConfig;

    assert!(version < SUPPORTED_SCHEMA_VERSION);
    let path =
        std::path::Path::new(&store.path).with_file_name(format!("previous-{version}.sqlite"));
    assert!(!path.exists());
    support::create_database_at_version(&path, version);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut previous = rusqlite::Connection::open(&path).unwrap();
    schema::configure(&mut previous, schema::BUSY_TIMEOUT_MS).unwrap();
    // Complete the empty usage data migration, as standalone creation does.
    // Its generation/state rows are copied from the already initialized seed.
    previous
        .execute_batch(
            "drop view billable_usage_events;
         alter table usage_events rename to usage_events_legacy;
         alter table usage_events_next rename to usage_events;
         create view billable_usage_events as
           select e.*, c.effective_project_id as project_id
           from usage_events e join usage_path_contexts c on c.id = e.path_context_id
           where e.branch_scope = 'local';
         drop table usage_events_legacy;",
        )
        .unwrap();
    drop(previous);

    let conn = &store.conn;
    conn.execute("attach database ? as previous", [path.to_str().unwrap()])
        .unwrap();
    conn.pragma_update(None, "foreign_keys", false).unwrap();
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)
        .unwrap();
    conn.execute_batch("begin immediate").unwrap();
    let mut tables = conn
        .prepare("pragma previous.table_list")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    // External-content FTS indexes are populated after their content tables.
    tables.sort_by_key(|(_, kind, _)| kind == "virtual");
    for (table, kind, without_rowid) in tables {
        if !matches!(kind.as_str(), "table" | "virtual")
            || table.starts_with("sqlite_")
            || table == "schema_version"
        {
            continue;
        }
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let columns = conn
            .prepare(&format!("pragma previous.table_info({quoted})"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut columns = columns
            .into_iter()
            .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
            .collect::<Vec<_>>();
        let source_without_rowid: i64 = conn
            .query_row(
                "select wr from pragma_table_list where schema='main' and name=?",
                [&table],
                |row| row.get(0),
            )
            .unwrap();
        if without_rowid == 0 && source_without_rowid == 0 {
            columns.insert(0, "rowid".to_owned());
        }
        let columns = columns.join(",");
        if kind != "virtual" {
            conn.execute_batch(&format!("delete from previous.{quoted}"))
                .unwrap();
        }
        conn.execute_batch(&format!(
            "insert into previous.{quoted}({columns}) select {columns} from main.{quoted}"
        ))
        .unwrap();
        for (left, right) in [("main", "previous"), ("previous", "main")] {
            let changed: i64 = conn.query_row(&format!(
                "select count(*) from (select {columns} from {left}.{quoted} except select {columns} from {right}.{quoted})"
            ), [], |row| row.get(0)).unwrap();
            assert_eq!(changed, 0, "historical fixture lost rows in {table}");
        }
    }
    conn.execute_batch(
        "delete from previous.sqlite_sequence;
         insert into previous.sqlite_sequence select * from main.sqlite_sequence
         where name in (select name from previous.sqlite_schema where type='table');",
    )
    .unwrap();
    conn.execute(
        "update previous.database_state set last_optimized_schema_version=? where id=1",
        [version],
    )
    .unwrap();
    assert_eq!(
        conn.query_row(
            "select count(*) from pragma_foreign_key_check(null, 'previous')",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    conn.execute_batch("commit; detach database previous")
        .unwrap();
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, true)
        .unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    drop(store);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    schema::configure(&mut conn, schema::BUSY_TIMEOUT_MS).unwrap();
    assert_eq!(schema::last_applied_version(&conn).unwrap(), version);
    let checkpoints_version = schema::MIGRATIONS
        .iter()
        .find(|migration| {
            migration
                .filename
                .ends_with("_session_parse_checkpoints.sql")
        })
        .unwrap()
        .version;
    let expected_checkpoints_objects = if version >= checkpoints_version { 3 } else { 0 };
    assert_eq!(conn.query_row("select count(*) from sqlite_schema where name in ('session_parse_checkpoints','idx_session_parse_checkpoints_session','idx_tool_calls_session_tool_index')", [], |row| row.get::<_, i64>(0)).unwrap(), expected_checkpoints_objects);
    Store {
        conn,
        path: path.display().to_string(),
        mode: OwnerMode::Standalone,
    }
}

fn before_snapshot_fields_upgrade(store: Store) -> Store {
    let migration = codex_sessions_collector::store::schema::MIGRATIONS
        .iter()
        .find(|entry| entry.filename.ends_with("_hub_snapshot_fields.sql"))
        .unwrap();
    let store = previous_schema_fixture(store, migration.version - 1);
    let columns: i64 = store.conn.query_row("select count(*) from pragma_table_info('sessions') where name in ('cache_write_input_tokens','reasoning_output_tokens','project_hints_json')", [], |r| r.get(0)).unwrap();
    assert_eq!(columns, 0);
    store
}

#[test]
fn ff6675c_plain_outbox_rows_are_delivered_once_unchanged() {
    let temp = TempDir::new("legacy-rows");
    let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let store = before_snapshot_fields_upgrade(store);
    let db = std::path::PathBuf::from(&store.path);
    let mut expected = Vec::new();
    for i in 0..3 {
        let raw = serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(
            sample_snapshot(&format!("legacy-{i}")),
        ))))
        .unwrap()
        .replacen(
            "\"version\":2",
            "\"version\":1, \"unknown\": {\"retained\":true}",
            1,
        );
        let stored = raw.clone();
        let key = if i == 2 {
            None
        } else {
            Some(format!("session:legacy-{i}"))
        };
        store.conn.execute("insert into collector_upload_outbox(record_json,created_at_utc,record_key) values (?,'now',?)",rusqlite::params![stored,key]).unwrap();
        expected.push(raw);
    }
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!((report.sent, report.pending), (3, 0));
    let again = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(again.sent, 0);
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let wire = fake.wire.lock().unwrap();
    assert_eq!(wire.len(), bodies.len());
    let raw_body = &wire[0].raw_body;
    let prefix = b"\"records\":[";
    let start = raw_body
        .windows(prefix.len())
        .position(|part| part == prefix)
        .unwrap()
        + prefix.len();
    assert!(raw_body.ends_with(b"]}"));
    assert_eq!(
        &raw_body[start..raw_body.len() - 2],
        expected.join(",").as_bytes(),
        "legacy envelopes must retain their raw whitespace and unknown fields"
    );
}

#[test]
fn ff6675c_plain_and_packed_dead_letters_rebuild_from_rows_after_upgrade() {
    let temp = TempDir::new("legacy-dead");
    let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let cases = [("legacy-dead-plain", false), ("legacy-dead-packed", true)];
    for (session, _) in cases {
        let mut current = sample_snapshot(session);
        current.messages[0].content_plain = format!("current stored {session}");
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                current,
            )))])
            .unwrap();
    }
    let store = before_snapshot_fields_upgrade(store);
    let db = std::path::PathBuf::from(&store.path);
    store
        .conn
        .execute("delete from collector_upload_outbox", [])
        .unwrap();
    let mut stored_letters = Vec::new();
    for (index, (session, packed)) in cases.iter().enumerate() {
        let mut old = sample_snapshot(session);
        old.messages[0].content_plain = "STALE HISTORICAL LETTER".into();
        let mut envelope = Envelope::new(Record::SessionSnapshot(Box::new(old)));
        envelope.version = 1;
        let raw = serde_json::to_string(&envelope).unwrap();
        let stored = if *packed {
            legacy_packed()
        } else {
            raw.clone()
        };
        let key = format!("session:session:{session}");
        store.conn.execute("insert into collector_upload_dead_letters(outbox_id,record_key,record_json,created_at_utc,failed_at_utc,http_status,error) values (?,?,?,'2000-01-01','2000-01-01',null,'ff6675c local size refusal')",rusqlite::params![index as i64+1,key,stored]).unwrap();
        store
            .conn
            .execute(
                "update collector_hub_record_state set record_hash=? where record_key=?",
                rusqlite::params![
                    codex_sessions_collector::dart::sha256_hex(raw.as_bytes()),
                    key
                ],
            )
            .unwrap();
        stored_letters.push(stored);
    }
    drop(store);
    let upgraded = Store::open(&db, OwnerMode::Standalone).unwrap();
    let preserved: Vec<String> = upgraded
        .conn
        .prepare("select record_json from collector_upload_dead_letters order by id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        preserved, stored_letters,
        "the schema upgrade preserves both stored representations"
    );
    assert_eq!(hub_client::pending(&upgraded.conn).unwrap(), 0);
    drop(upgraded);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(report.requeued, cases.len());
    assert_eq!(report.pending, 0);
    assert_eq!(
        local_count(&db, "select count(*) from collector_upload_dead_letters"),
        0
    );
    let bodies = fake.bodies.lock().unwrap();
    let records: Vec<&Value> = bodies
        .iter()
        .flat_map(|b| b["records"].as_array().unwrap())
        .collect();
    assert_eq!(report.sent, records.len());
    let snapshots: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "session_snapshot")
        .collect();
    assert_eq!(snapshots.len(), cases.len());
    for (session, _) in cases {
        let matches: Vec<_> = snapshots
            .iter()
            .filter(|r| r["record"]["session"]["session_id"] == session)
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["version"], 2);
        assert_eq!(
            matches[0]["record"]["messages"][0]["content_plain"],
            format!("current stored {session}")
        );
    }
    assert!(
        records
            .iter()
            .all(|r| !r.to_string().contains("STALE HISTORICAL LETTER"))
    );
    let sent_batches = bodies.len();
    drop(bodies);
    assert_eq!(
        hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN)
            .unwrap()
            .sent,
        0
    );
    assert_eq!(fake.bodies.lock().unwrap().len(), sent_batches);
}

#[test]
fn ff6675c_envelope_hash_transitions_once_on_post_upgrade_ingest() {
    for legacy_payload_pending in [false, true] {
        let temp = TempDir::new("legacy-hash");
        let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
        let db = paired_database(&temp, &fake.url);
        let snapshot = sample_snapshot("old-hash");
        let mut envelope = Envelope::new(Record::SessionSnapshot(Box::new(snapshot.clone())));
        envelope.version = 1;
        let raw = serde_json::to_string(&envelope).unwrap();
        let old_hash = codex_sessions_collector::dart::sha256_hex(raw.as_bytes());
        let key = "session:session:old-hash";
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store.apply(vec![envelope.clone()]).unwrap();
        let store = before_snapshot_fields_upgrade(store);
        let db = std::path::PathBuf::from(&store.path);
        store
            .conn
            .execute("delete from collector_upload_outbox", [])
            .unwrap();
        store
            .conn
            .execute(
                "update collector_hub_record_state set record_hash=? where record_key=?",
                rusqlite::params![old_hash, key],
            )
            .unwrap();
        let legacy_id = legacy_payload_pending.then(|| {
            store.conn.execute("insert into collector_upload_outbox(record_key,record_json,created_at_utc) values (?,?,'2000-01-01')",rusqlite::params![key,raw]).unwrap();
            store.conn.last_insert_rowid()
        });
        drop(store);
        let upgraded = Store::open(&db, OwnerMode::Standalone).unwrap();
        assert_eq!(
            upgraded
                .conn
                .query_row(
                    "select record_hash from collector_hub_record_state where record_key=?",
                    [key],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            old_hash
        );
        upgraded.apply(vec![envelope.clone()]).unwrap();
        let queued = || {
            let rows: Vec<(i64, String, String)> = upgraded
                .conn
                .prepare(
                    "select id,record_key,record_json from collector_upload_outbox order by id",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                rows.len(),
                1,
                "an old envelope hash must neither suppress nor duplicate the first new ingest"
            );
            assert_eq!(rows[0].1, key);
            assert_eq!(rows[0].2, hub_client::SESSION_REF);
            rows[0].0
        };
        let first = queued();
        if let Some(old_id) = legacy_id {
            assert!(first > old_id);
        }
        let digest = codex_sessions_collector::hub_snapshot::state_digest(
            &upgraded.conn,
            "session:old-hash",
        )
        .unwrap()
        .unwrap();
        assert_ne!(digest, old_hash);
        assert_eq!(
            upgraded
                .conn
                .query_row(
                    "select record_hash from collector_hub_record_state where record_key=?",
                    [key],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            digest
        );
        upgraded.apply(vec![envelope.clone()]).unwrap();
        assert_eq!(
            queued(),
            first,
            "the second unchanged ingest must preserve the reference identity"
        );
        drop(upgraded);
        let report =
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
        assert_eq!((report.sent, report.pending), (1, 0));
        let bodies = fake.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["records"].as_array().unwrap().len(), 1);
        assert_eq!(bodies[0]["records"][0]["version"], 2);
        assert_eq!(
            bodies[0]["records"][0]["record"]["session"]["session_id"],
            "old-hash"
        );
        drop(bodies);
        let upgraded = Store::open(&db, OwnerMode::Standalone).unwrap();
        upgraded.apply(vec![envelope]).unwrap();
        assert_eq!(hub_client::pending(&upgraded.conn).unwrap(), 0);
        drop(upgraded);
        assert_eq!(
            hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN)
                .unwrap()
                .sent,
            0
        );
        assert_eq!(fake.bodies.lock().unwrap().len(), 1);
    }
}

#[test]
fn failed_batch_persistence_never_uploads_and_failed_ack_commit_retries_identity() {
    let temp = TempDir::new("batch-commit");
    let real = start(&temp);
    let real_url = real.url.clone();
    let fake = fake_hub(Box::new(move |body| {
        let ack: Value = ureq::post(format!("{real_url}/v1/ingest"))
            .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
            .send_json(body)
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        Some((200, ack.to_string()))
    }));
    let db = paired_database(&temp, &fake.url);
    queue_sessions(&db, &["commit"]);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    store.conn.execute_batch("create trigger fail_persist before update of inflight_batch_id on collector_hub_state when new.inflight_batch_id is not null begin select raise(abort,'synthetic persist failure'); end;").unwrap();
    assert!(
        hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN)
            .unwrap_err()
            .contains("synthetic persist failure")
    );
    assert!(fake.bodies.lock().unwrap().is_empty());
    assert_eq!(hub_client::pending(&store.conn).unwrap(), 1);
    store.conn.execute_batch("drop trigger fail_persist; create table deferred_failure(id integer primary key,parent integer references deferred_failure(id) deferrable initially deferred); create trigger fail_ack after delete on collector_upload_outbox begin insert into deferred_failure values (1,999); end;").unwrap();
    assert!(hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).is_err());
    assert_eq!(hub_client::pending(&store.conn).unwrap(), 1);
    store.conn.execute_batch("drop trigger fail_ack").unwrap();
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(
        (report.sent, report.pending, report.last_sequence),
        (1, 0, 1)
    );
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(session_count(&real, "machine-a"), 1);
}

#[test]
fn legacy_packed_rows_rebuild_or_prune_across_queue_paths() {
    for dead in [false, true] {
        for inflight in [false, true] {
            let temp = TempDir::new("legacy-packed-matrix");
            let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
            let db = paired_database(&temp, &fake.url);
            let store = Store::open(&db, OwnerMode::Standalone).unwrap();
            let mut snapshot = sample_snapshot("packed-current");
            snapshot.messages[0].content_plain = "CURRENT ROWS NOT PACKED DATA".into();
            store
                .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                    snapshot,
                )))])
                .unwrap();
            store
                .conn
                .execute("delete from collector_upload_outbox", [])
                .unwrap();
            // The bytes field and data are deliberately unusable by the removed decoder.
            let packed =
                r#"{"outbox_encoding":"zstd-base64","data":"not base64","bytes":9999999999}"#;
            let keys = [
                Some("session:session:packed-current"),
                None,
                Some("session:absent"),
                Some("status:invalid"),
            ];
            for (index, key) in keys.iter().enumerate() {
                if dead {
                    store.conn.execute("insert into collector_upload_dead_letters(outbox_id,record_key,record_json,created_at_utc,failed_at_utc,http_status,error) values (?,?,?,'now','now',422,'old refusal')", rusqlite::params![index as i64 + 1,key,packed]).unwrap();
                } else {
                    store.conn.execute("insert into collector_upload_outbox(record_key,record_json,created_at_utc) values (?,?,'now')", rusqlite::params![key,packed]).unwrap();
                }
            }
            assert_eq!(
                hub_client::dead_letters(&store.conn).unwrap().0,
                if dead { keys.len() as i64 } else { 0 }
            );
            if inflight && !dead {
                store.conn.execute("update collector_hub_state set inflight_batch_id='old-packed-batch',inflight_last_id=(select max(id) from collector_upload_outbox) where id=1", []).unwrap();
            }
            drop(store);
            let report =
                hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
            assert_eq!(
                report.pruned,
                keys.len() - 1,
                "dead={dead}, inflight={inflight}: {report:?}"
            );
            assert_eq!(report.dead_lettered, 0);
            assert_eq!(report.pending, 0);
            assert_eq!(
                local_count(&db, "select count(*) from collector_upload_dead_letters"),
                0
            );
            let bodies = fake.bodies.lock().unwrap();
            let snapshots: Vec<_> = bodies
                .iter()
                .flat_map(|b| b["records"].as_array().unwrap())
                .filter(|r| r["kind"] == "session_snapshot")
                .collect();
            assert_eq!(snapshots.len(), 1);
            assert_eq!(
                snapshots[0]["record"]["messages"][0]["content_plain"],
                "CURRENT ROWS NOT PACKED DATA"
            );
            assert!(
                !serde_json::to_string(&*bodies)
                    .unwrap()
                    .contains("outbox_encoding")
            );
        }
    }
}

#[test]
fn legacy_packed_orphan_inflight_retains_identity_after_lost_ack() {
    legacy_packed_orphan_inflight_recovers(true);
}

#[test]
fn legacy_packed_orphan_inflight_retains_identity_before_hub_commit() {
    legacy_packed_orphan_inflight_recovers(false);
}

fn legacy_packed_orphan_inflight_recovers(committed: bool) {
    let temp = TempDir::new("legacy-packed-orphan-inflight");
    let real = start(&temp);
    if committed {
        upload(
            &real,
            MACHINE_A_TOKEN,
            1,
            "orphan-batch",
            vec![record("previously-committed")],
        )
        .unwrap();
    }
    let real_url = real.url.clone();
    let fake = fake_hub(Box::new(move |body| {
        let ack: Value = ureq::post(format!("{real_url}/v1/ingest"))
            .header("Authorization", format!("Bearer {MACHINE_A_TOKEN}"))
            .send_json(body)
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        Some((200, ack.to_string()))
    }));
    let db = paired_database(&temp, &fake.url);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    store
        .conn
        .execute(
            "insert into collector_upload_outbox(record_json,created_at_utc) values (?,'now')",
            [legacy_packed()],
        )
        .unwrap();
    store.conn.execute("update collector_hub_state set inflight_batch_id='orphan-batch',inflight_last_id=(select max(id) from collector_upload_outbox) where id=1", []).unwrap();
    drop(store);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(
        (
            report.pruned,
            report.sent,
            report.batches,
            report.pending,
            report.last_sequence
        ),
        (1, 0, 1, 0, 1)
    );
    {
        let bodies = fake.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["batch_id"], "orphan-batch");
        assert_eq!(bodies[0]["sequence"], 1);
        assert_eq!(bodies[0]["records"], json!([]));
    }
    queue_sessions(&db, &["subsequent-valid"]);
    let report = hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).unwrap();
    assert_eq!(
        (report.sent, report.pending, report.last_sequence),
        (1, 0, 2)
    );
    let bodies = fake.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["sequence"], 2);
    assert_ne!(bodies[1]["batch_id"], "orphan-batch");
    assert_eq!(
        session_count(&real, "machine-a"),
        if committed { 2 } else { 1 }
    );
}

#[test]
fn legacy_packed_status_resync_then_retry_matches_outbox() {
    for dead in [false, true] {
        let temp = TempDir::new("packed-resync");
        let fake = fake_hub(Box::new(|body| Some(acknowledge(body))));
        let db = paired_database(&temp, &fake.url);
        queue_sessions(&db, &["resync-current"]);
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        store
            .conn
            .execute("delete from collector_upload_outbox", [])
            .unwrap();
        for key in [Some("session:session:resync-current"), None] {
            if dead {
                store.conn.execute("insert into collector_upload_dead_letters(outbox_id,record_key,record_json,created_at_utc,failed_at_utc,http_status,error) values (1,?,?,'now','now',422,'old refusal')",rusqlite::params![key,legacy_packed()]).unwrap();
            } else {
                store.conn.execute("insert into collector_upload_outbox(record_key,record_json,created_at_utc) values (?,?,'now')",rusqlite::params![key,legacy_packed()]).unwrap();
            }
        }
        drop(store);
        let status = json_output(&hub_command(&db, "status", MACHINE_A_TOKEN));
        assert_eq!(status["dead_letters"], if dead { 2 } else { 0 });
        assert_eq!(status["pending"], if dead { 0 } else { 2 });
        if dead {
            assert_eq!(status["recent_dead_letters"].as_array().unwrap().len(), 2);
            assert_eq!(status["recent_dead_letters"][0]["http_status"], 422);
        }
        json_output(&hub_command(&db, "resync", MACHINE_A_TOKEN));
        // Resync resets delivery bookkeeping but retains the historical queue.
        let status = json_output(&hub_command(&db, "status", MACHINE_A_TOKEN));
        assert_eq!(status["dead_letters"], if dead { 2 } else { 0 });
        assert_eq!(status["pending"], if dead { 0 } else { 2 });
        let report = json_output(&hub_command(&db, "sync", MACHINE_A_TOKEN));
        assert_eq!(report["sent"], if dead { 2 } else { 1 });
        assert_eq!(report["pruned_dead_letters"], 1);
        assert_eq!(report["pending"], 0);
        let status = json_output(&hub_command(&db, "status", MACHINE_A_TOKEN));
        assert_eq!(status["dead_letters"], 0);
        assert_eq!(status["pending"], 0);
        let bodies = fake.bodies.lock().unwrap();
        let records: Vec<_> = bodies
            .iter()
            .flat_map(|b| b["records"].as_array().unwrap())
            .collect();
        // Existing dead-letter reconciliation rebuilds snapshot plus source status.
        assert_eq!(records.len(), if dead { 2 } else { 1 });
        let snapshots: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "session_snapshot")
            .collect();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            snapshots[0]["record"]["session"]["session_id"],
            "resync-current"
        );
        assert!(
            !serde_json::to_string(&*bodies)
                .unwrap()
                .contains("outbox_encoding")
        );
    }
}

#[test]
fn legacy_packed_discovery_rechecks_competing_reference_replacement() {
    use codex_sessions_collector::store::write_budget::WriteChunkScope;
    use std::{cell::Cell, rc::Rc};
    let temp = TempDir::new("packed-race");
    let fake = fake_hub(Box::new(|_| {
        Some((500, "synthetic transient failure".into()))
    }));
    let db = paired_database(&temp, &fake.url);
    queue_sessions(&db, &["race-first", "race-second"]);
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    store
        .conn
        .execute(
            "update collector_upload_outbox set record_json=?",
            [legacy_packed()],
        )
        .unwrap();
    let second: i64 = store
        .conn
        .query_row("select max(id) from collector_upload_outbox", [], |r| {
            r.get(0)
        })
        .unwrap();
    drop(store);
    // max_units=1 commits the first discovered ID before processing the second.
    // Raw SQL on another connection is a competing writer, outside the collector lease.
    codex_sessions_collector::store::connection::ensure().unwrap();
    let foreign = rusqlite::Connection::open(&db).unwrap();
    let fired = Rc::new(Cell::new(false));
    let observed = fired.clone();
    let replacement = r#"{"outbox_ref":"session_snapshot","bytes":123}"#;
    let observer = WriteChunkScope::observe(move |phase| {
        if phase == "hub_reconcile" && !observed.replace(true) {
            assert_eq!(foreign.execute("update collector_upload_outbox set record_json=? where id=? and record_key='session:session:race-second'",rusqlite::params![replacement,second]).unwrap(),1);
        }
    });
    assert!(hub_client::sync(&db, OwnerMode::Standalone, &fake.url, MACHINE_A_TOKEN).is_err());
    drop(observer);
    assert!(fired.get(), "competing writer must run after discovery");
    assert_eq!(
        fake.bodies.lock().unwrap().len(),
        1,
        "reach the upload, not a setup failure"
    );
    let store = Store::open(&db, OwnerMode::Standalone).unwrap();
    let actual: String = store
        .conn
        .query_row(
            "select record_json from collector_upload_outbox where id=?",
            [second],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        actual, replacement,
        "normal reference installed after discovery must not be rewritten"
    );
}

#[test]
fn submission_provenance_codex_wire_labels_cannot_type_a_row_at_hub() {
    let temp = TempDir::new("codex-wire-origin");
    let hub = start(&temp);
    let mut old = record("old-codex-wire");
    old["record"]["messages"][0]["submission_origin"] = json!("typed");
    let mut current = record("new-codex-wire");
    current["record"]["session"]["launch_marker"] = json!("cli");
    let row = &mut current["record"]["messages"][0];
    row["turn_trigger"] = json!("user");
    row["submission_evidence"] = json!("user.text");
    row["submission_origin"] = json!("typed");
    row["claude_prompt_shape"] = json!(true);
    row["claude_native_metadata"] = json!({});
    upload(&hub, MACHINE_A_TOKEN, 1, "codex-wire", vec![old, current]).unwrap();
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from message_submission_origins where submission_origin='unknown'"
        ),
        2
    );
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from message_submission_origins where submission_origin='typed'"
        ),
        0
    );
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from messages where turn_trigger='user' and submission_evidence='user.text'"
        ),
        1
    );
}

#[test]
fn submission_provenance_all_wire_cases_are_ineligible_at_hub() {
    let temp = TempDir::new("wire-authority");
    let hub = start(&temp);
    let cases = support::submission_wire_cases();
    let total = cases.len() as i64;
    for (index, batch) in cases.chunks(64).enumerate() {
        let sequence = index as i64 + 1;
        upload(
            &hub,
            MACHINE_A_TOKEN,
            sequence,
            &format!("wire-authority-{sequence}"),
            batch.to_vec(),
        )
        .unwrap();
    }
    assert_eq!(hub_rows(&temp, "select count(*) from messages"), total);
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from messages where provenance_producer is not null"
        ),
        0
    );
    assert_eq!(
        hub_rows(
            &temp,
            "select count(*) from message_submission_origins where submission_origin='typed'"
        ),
        0
    );
}
