//! Local ingestion proof for the Codex collector (T-119).
//!
//! Every test uses isolated temporary folders and databases. Tests that need
//! a viewer database build one from the same SQL files the viewer applies and
//! record the viewer as owner; `app/test/app/collector_ingestion_compat_test.dart`
//! additionally proves the viewer's production reads against databases the
//! collector wrote.
#![recursion_limit = "256"]

mod support;

use std::path::Path;

use codex_sessions_collector::codex::parser::{ParserOptions, SourceType, Usage, parse_file};
use codex_sessions_collector::contract::{self, Envelope, Record};
use rusqlite::Connection;
use serde_json::{Value, json};

use support::{TempDir, collector, viewer_database};

#[test]
fn t3_lineage_resolves_scoped_native_refs_and_is_optional() {
    use codex_sessions_collector::{
        store::{OwnerMode, Store},
        t3,
    };
    let temp = TempDir::new("t3-lineage");
    let db = viewer_database(&temp);
    #[cfg(debug_assertions)]
    let audit = codex_sessions_collector::store::write_budget::audit::WriteAudit::start();
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    for id in ["root", "fork", "nested", "orphan"] {
        apply_physical(&store, support::sample_snapshot(id));
    }
    let mut collision = support::sample_snapshot("root");
    collision.harness = "claude".to_owned();
    collision.source.path = "C:\\synthetic\\claude-root.jsonl".to_owned();
    apply_physical(&store, collision);
    let mut other_source = support::sample_snapshot("fork");
    other_source.source.environment = "wsl".to_owned();
    other_source.source.path = "\\\\wsl\\synthetic\\fork.jsonl".to_owned();
    apply_physical(&store, other_source);
    let path = temp.path().join("statev2.sqlite");
    codex_sessions_collector::store::connection::ensure().unwrap();
    let t3db = Connection::open(&path).unwrap();
    for table in ["threads", "provider_threads"] {
        t3db.execute_batch(&format!(
            "create table orchestration_v2_projection_{table}(payload_json text not null)"
        ))
        .unwrap();
    }
    for (id, parent, relationship) in [
        ("root", None, None),
        ("fork", Some("root"), Some("fork")),
        ("nested", Some("fork"), Some("subagent")),
        ("orphan", Some("missing"), Some("subagent")),
    ] {
        let thread = json!({"id": format!("app-{id}"), "lineage": {"parentThreadId": parent.map(|p| format!("app-{p}")), "relationshipToParent": relationship, "rootThreadId": "app-root"}});
        t3db.execute(
            "insert into orchestration_v2_projection_threads values (?)",
            [thread.to_string()],
        )
        .unwrap();
        let provider = json!({"id": format!("internal-{id}"), "driver": "codex", "providerInstanceId": "codex_personal", "providerSessionId": "not-native-id", "appThreadId": format!("app-{id}"), "nativeThreadRef": {"driver": "codex", "nativeId": id, "strength": "strong"}});
        t3db.execute(
            "insert into orchestration_v2_projection_provider_threads values (?)",
            [provider.to_string()],
        )
        .unwrap();
    }
    let mut claude_child = support::sample_snapshot("claude-child");
    claude_child.harness = "claude".to_owned();
    apply_physical(&store, claude_child);
    t3db.execute("insert into orchestration_v2_projection_threads values (?)", [json!({"id":"app-claude-child", "lineage":{"parentThreadId":"app-root","relationshipToParent":"fork","rootThreadId":"app-root"}}).to_string()]).unwrap();
    t3db.execute("insert into orchestration_v2_projection_provider_threads values (?)", [json!({"driver":"claudeAgent","appThreadId":"app-claude-child","nativeThreadRef":{"driver":"claudeAgent","nativeId":"claude-child","strength":"strong"}}).to_string()]).unwrap();
    for reference in [
        json!({"driver":"codex","nativeId":"fork","strength":"weak"}),
        json!({"driver":"claudeAgent","nativeId":"fork","strength":"strong"}),
    ] {
        t3db.execute("insert into orchestration_v2_projection_provider_threads values (?)", [json!({"driver":"codex","appThreadId":"must-not-match", "nativeThreadRef":reference}).to_string()]).unwrap();
    }
    let before_revision: i64 = store
        .conn
        .query_row("select revision from session_change_state", [], |r| {
            r.get(0)
        })
        .unwrap();
    let row_id = |native: &str| -> String {
        store.conn.query_row("select id from sessions where session_id = ? and harness = 'codex' and source_type = 'windows'", [native], |r| r.get(0)).unwrap()
    };
    let relation = |native: &str| -> (Option<String>, Option<String>, Option<String>) {
        store.conn.query_row("select t3_parent_thread_id, t3_parent_session_id, t3_relationship from sessions where id = ?", [row_id(native)], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap()
    };
    assert_eq!(t3::import(&store.conn, &path, "windows").unwrap(), 5);
    assert_eq!(relation("root"), (None, None, None));
    assert_eq!(
        relation("fork"),
        (
            Some("app-root".into()),
            Some(row_id("root")),
            Some("fork".into())
        )
    );
    assert_eq!(
        relation("nested"),
        (
            Some("app-fork".into()),
            Some(row_id("fork")),
            Some("subagent".into())
        )
    );
    assert_eq!(
        relation("orphan"),
        (Some("app-missing".into()), None, Some("subagent".into()))
    );
    assert_eq!(store.conn.query_row("select count(*) from sessions where ((harness='claude' and session_id='root') or source_type='wsl') and t3_parent_thread_id is not null", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
    let revision: i64 = store
        .conn
        .query_row("select revision from session_change_state", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(revision > before_revision);
    assert!(
        store
            .conn
            .query_row(
                "select revision > ? and deleted = 0 from session_changes where session_id = ?",
                rusqlite::params![before_revision, row_id("fork")],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    assert_eq!(store.conn.query_row("select t3_parent_session_id from sessions where harness='claude' and session_id='claude-child'", [], |r| r.get::<_,String>(0)).unwrap(), row_id("root"));
    t3::import(&store.conn, &path, "windows").unwrap();
    assert_eq!(
        store
            .conn
            .query_row("select revision from session_change_state", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        revision
    );
    // Reingesting provider snapshots must not wipe independent T3 provenance.
    apply_physical(&store, support::sample_snapshot("fork"));
    assert_eq!(relation("fork").2.as_deref(), Some("fork"));
    assert!(t3::import(&store.conn, &temp.path().join("missing.sqlite"), "windows").is_err());
    let incompatible = temp.path().join("state.sqlite");
    codex_sessions_collector::store::connection::ensure().unwrap();
    Connection::open(&incompatible)
        .unwrap()
        .execute_batch("create table projection_threads(thread_id text)")
        .unwrap();
    assert!(t3::import(&store.conn, &incompatible, "windows").is_err());
    assert_eq!(relation("fork").2.as_deref(), Some("fork"));
    t3db.execute_batch("begin exclusive").unwrap();
    assert!(t3::import(&store.conn, &path, "windows").is_err());
    t3db.execute_batch("rollback").unwrap();
    // Ambiguous provider-instance bindings must leave parent explicitly unresolved.
    t3db.execute("insert into orchestration_v2_projection_provider_threads values (?)", [json!({"driver":"codex", "providerInstanceId":"codex_work", "appThreadId":"other-root", "nativeThreadRef":{"driver":"codex","nativeId":"root","strength":"strong"}}).to_string()]).unwrap();
    t3::import(&store.conn, &path, "windows").unwrap();
    assert_eq!(relation("fork").1, None);
    // A successful authoritative root snapshot clears obsolete T3 links.
    t3db.execute("update orchestration_v2_projection_threads set payload_json = ? where json_extract(payload_json, '$.id') = 'app-fork'", [json!({"id":"app-fork", "lineage":{"parentThreadId":null,"relationshipToParent":null,"rootThreadId":"app-fork"}}).to_string()]).unwrap();
    t3::import(&store.conn, &path, "windows").unwrap();
    assert_eq!(relation("fork"), (None, None, None));
    #[cfg(debug_assertions)]
    {
        assert!(audit.report().commits > 0);
        audit.assert_complete();
    }
}

#[test]
fn t3_lineage_scan_reads_configured_state_after_cached_collection() {
    let temp = TempDir::new("t3-scan");
    let db = viewer_database(&temp);
    let home = temp.path().join("codex");
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for id in ["root", "child"] {
        support::write_generated_session(&sessions.join(format!("{id}.jsonl")), id, 1);
    }
    let state = temp.path().join("statev2.sqlite");
    codex_sessions_collector::store::connection::ensure().unwrap();
    let t3 = Connection::open(&state).unwrap();
    t3.execute_batch("create table orchestration_v2_projection_threads(payload_json text); create table orchestration_v2_projection_provider_threads(payload_json text)").unwrap();
    for id in ["root", "child"] {
        t3.execute("insert into orchestration_v2_projection_threads values (?)", [json!({"id":id, "lineage":{"parentThreadId":if id == "child" {Some("root")} else {None},"relationshipToParent":if id == "child" {Some("fork")} else {None},"rootThreadId":"root"}}).to_string()]).unwrap();
        t3.execute("insert into orchestration_v2_projection_provider_threads values (?)", [json!({"driver":"codex","appThreadId":id,"nativeThreadRef":{"driver":"codex","nativeId":id,"strength":"strong"}}).to_string()]).unwrap();
    }
    let settings = temp.path().join("settings.toml");
    std::fs::write(
        &settings,
        format!(
            "[paths]\nwindows_codex_path = {}\nt3_state_path = {}\nt3_source_type = '{}'\n",
            json!(home.to_string_lossy()),
            json!(state.to_string_lossy()),
            SourceType::native().wire_name()
        ),
    )
    .unwrap();
    let scan = || {
        collector()
            .args(["codex", "scan", "--json", "--no-wsl-projects", "--db"])
            .arg(&db)
            .arg("--settings")
            .arg(&settings)
            .output()
            .unwrap()
    };
    for _ in 0..2 {
        let output = scan();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        codex_sessions_collector::store::connection::ensure().unwrap();
        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            conn.query_row(
                "select t3_relationship from sessions where session_id='child'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "fork"
        );
    }
    // Unsupported installed-v1 state is a reported optional failure, not a scan failure.
    t3.execute_batch("drop table orchestration_v2_projection_threads")
        .unwrap();
    let output = scan();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Optional T3 lineage lookup unavailable")
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("root.jsonl"));
}

fn physical_snapshot(
    environment: &str,
    path: &str,
    stable: Option<&str>,
) -> contract::SessionSnapshot {
    let mut snapshot = support::sample_snapshot("physical-case");
    snapshot.session.session_id = stable.map(str::to_owned);
    snapshot.source.environment = environment.to_owned();
    snapshot.source.path = path.to_owned();
    snapshot.source.display_path = path.to_owned();
    snapshot.source.mapped_source_file_path = path.to_owned();
    snapshot.source.platform_path = path.to_owned();
    snapshot.source.unc_path = None;
    // Search keys are folded; they do not prove physical source equivalence.
    snapshot.source.normalized_path_keys = vec![path.to_lowercase()];
    snapshot
}

fn apply_physical(
    store: &codex_sessions_collector::store::Store,
    snapshot: contract::SessionSnapshot,
) {
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            snapshot,
        )))])
        .unwrap();
}

#[test]
fn posix_physical_case_copies_rank_evidence_without_same_file_shortcut() {
    use codex_sessions_collector::store::writer::canonical_snapshots;
    use codex_sessions_collector::store::{OwnerMode, Store};
    for environment in ["wsl", "linux", "windows", "macos"] {
        let temp = TempDir::new("physical_case_copies");
        let upper = temp
            .path()
            .join("Session.jsonl")
            .to_string_lossy()
            .into_owned();
        let lower = temp
            .path()
            .join("session.jsonl")
            .to_string_lossy()
            .into_owned();
        if cfg!(target_os = "linux") && environment == "linux" {
            std::fs::write(&upper, "newer physical source").unwrap();
            std::fs::write(&lower, "older physical source").unwrap();
            assert_ne!(
                std::fs::read(&upper).unwrap(),
                std::fs::read(&lower).unwrap()
            );
        }
        let store = Store::open(&temp.path().join("case.sqlite"), OwnerMode::Standalone).unwrap();
        let sensitive = matches!(environment, "wsl" | "linux");
        let mut newer = physical_snapshot(environment, &upper, Some("shared-logical-id"));
        newer.session.title = Some("newer evidence".to_owned());
        let mut older = physical_snapshot(environment, &lower, Some("shared-logical-id"));
        older.session.title = Some("older evidence".to_owned());
        older.session.last_message_at_utc = Some("2026-09-10T10:01:00Z".to_owned());
        older.source.modified_utc = "2026-09-10T10:01:00Z".to_owned();
        apply_physical(&store, newer.clone());
        apply_physical(&store, older.clone());
        let retained: (String, String) = store
            .conn
            .query_row("select source_file_path,title from sessions", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(
            retained,
            if sensitive {
                (upper.clone(), "newer evidence".to_owned())
            } else {
                (lower.clone(), "older evidence".to_owned())
            },
            "{environment}"
        );
        // Reparsing the actual same file may legitimately shorten its evidence.
        older.source.path = retained.0.clone();
        older.source.mapped_source_file_path = retained.0.clone();
        older.source.display_path = retained.0.clone();
        older.source.platform_path = retained.0;
        apply_physical(&store, older);
        assert_eq!(
            store
                .conn
                .query_row("select title from sessions", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "older evidence"
        );
        if sensitive {
            let equal_upper = physical_snapshot(environment, &upper, Some("tie"));
            let equal_lower = physical_snapshot(environment, &lower, Some("tie"));
            for batch in [
                vec![equal_lower.clone(), equal_upper.clone()],
                vec![equal_upper.clone(), equal_lower.clone()],
            ] {
                assert_eq!(
                    canonical_snapshots(batch)[0].1.source.path,
                    upper,
                    "case-sensitive physical tie-break is independent of batch order"
                );
            }
        }
    }
}

#[test]
fn posix_physical_case_null_id_fallback_keeps_its_pin_and_rows() {
    use codex_sessions_collector::store::{OwnerMode, Store};
    for environment in ["wsl", "linux", "windows", "macos"] {
        let temp = TempDir::new("physical_case_fallback");
        let upper = temp
            .path()
            .join("Session.jsonl")
            .to_string_lossy()
            .into_owned();
        let lower = temp
            .path()
            .join("session.jsonl")
            .to_string_lossy()
            .into_owned();
        let store = Store::open(&temp.path().join("case.sqlite"), OwnerMode::Standalone).unwrap();
        apply_physical(&store, physical_snapshot(environment, &upper, None));
        store
            .conn
            .execute("update sessions set is_pinned=1", [])
            .unwrap();
        apply_physical(&store, physical_snapshot(environment, &lower, None));
        apply_physical(
            &store,
            physical_snapshot(environment, &lower, Some("lower-stable")),
        );
        let sensitive = matches!(environment, "wsl" | "linux");
        let rows: i64 = store
            .conn
            .query_row("select count(*) from sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows,
            if sensitive { 2 } else { 1 },
            "{environment}: folded search keys must not delete another physical fallback"
        );
        let pin: i64 = store
            .conn
            .query_row(
                "select is_pinned from sessions where session_id='lower-stable'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            pin,
            i64::from(!sensitive),
            "{environment}: pin follows established physical source semantics"
        );
        if sensitive {
            let fallback: (Option<String>, i64) = store
                .conn
                .query_row(
                    "select session_id,is_pinned from sessions where source_file_path=?",
                    [&upper],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(fallback, (None, 1));
            apply_physical(
                &store,
                physical_snapshot(environment, &upper, Some("upper-stable")),
            );
            assert_eq!(
                store
                    .conn
                    .query_row("select count(*) from sessions", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                2
            );
            assert_eq!(
                store
                    .conn
                    .query_row(
                        "select is_pinned from sessions where session_id='upper-stable'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                1
            );
            assert_eq!(
                store
                    .conn
                    .query_row(
                        "select is_pinned from sessions where session_id='lower-stable'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                0
            );
        }
    }
}

#[test]
fn posix_native_mapping_and_status_identity_keep_settled_case_policy() {
    use codex_sessions_collector::codex::parser::SourceType;
    use codex_sessions_collector::path_mapping::{HOST_PATHS_ARE_CASE_SENSITIVE, PathMapper};
    use codex_sessions_collector::store::writer::source_status_id;
    let mapper = PathMapper::new("ignored WSL root");
    for environment in [SourceType::Linux, SourceType::Macos] {
        let path = "/mnt/c/Windows/home/Session.jsonl";
        let mapped = mapper.map_native_path(path, environment);
        assert_eq!(mapped.source_type, environment);
        assert_eq!(mapped.source_file_path, path);
        assert_eq!(mapped.platform_path, path);
        assert_eq!(mapped.source_file_unc_path, None);
        assert_eq!(
            mapped.normalized_path_keys,
            vec!["/mnt/c/windows/home/session.jsonl"]
        );
    }
    assert_eq!(
        source_status_id("/tmp/Session") == source_status_id("/tmp/session"),
        !HOST_PATHS_ARE_CASE_SENSITIVE
    );
    // Source fallback IDs keep their historical raw spelling; logical identity
    // promotion associates a stable ID with the same physical source.
    let temp = TempDir::new("posix_case_identity");
    let db = temp.path().join("native.sqlite");
    let store = codex_sessions_collector::store::Store::open(
        &db,
        codex_sessions_collector::store::OwnerMode::Standalone,
    )
    .unwrap();
    for (path, stable) in [
        ("/tmp/Session", None),
        ("/tmp/Session", Some("stable-native")),
    ] {
        let mut snapshot = support::sample_snapshot("case");
        snapshot.session.session_id = stable.map(str::to_owned);
        snapshot.source.environment = "linux".to_owned();
        snapshot.source.path = path.to_owned();
        snapshot.source.display_path = path.to_owned();
        snapshot.source.mapped_source_file_path = path.to_owned();
        snapshot.source.platform_path = path.to_owned();
        snapshot.source.normalized_path_keys = Vec::new();
        store
            .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
                snapshot,
            )))])
            .unwrap();
    }
    assert_eq!(
        store
            .conn
            .query_row("select count(*) from sessions", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .conn
            .query_row("select session_id from sessions", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "stable-native"
    );
}

#[cfg(unix)]
#[test]
fn posix_builtin_collection_stores_native_snapshots_and_error_statuses() {
    use codex_sessions_collector::codex::parser::SourceType;
    let temp = TempDir::new("posix_native_ingest");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let bad = support::day_folder(&home).join("Windows-wsl-malformed.jsonl");
    std::fs::write(&bad, "{broken json\n").unwrap();
    let db = temp.path().join("native.sqlite");
    let output = collector()
        .args(["codex", "scan", "--standalone"])
        .arg(&db)
        .arg("--windows-root")
        .arg(&home)
        .arg("--no-wsl-projects")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = Connection::open(&db).unwrap();
    let mut statement = conn.prepare("select source_type from sessions").unwrap();
    let types: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        types.len() >= 2,
        "must include snapshot and parse-error placeholder"
    );
    assert!(
        types
            .iter()
            .all(|kind| kind == SourceType::native().wire_name())
    );
    assert_eq!(
        conn.query_row(
            "select count(*) from sessions where scan_status='parse_error'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

// ---------------------------------------------------------------------------
// Parser goldens
//
// `samples/collector-parity/expected` holds the collector's normalized parser
// output for every fixture in `samples/collector-parity/sessions`. The goldens
// started as the retired Dart parser's output; the collector owns them now.
// After an intended parser change, regenerate them with
// `CODEX_PARITY_UPDATE=1 cargo test --test local_ingestion parser_output`,
// review the diff, and bump `PARSER_VERSION` when stored rows change.

fn usage_view(usage: &Usage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "cached_input_tokens": usage.cached_input_tokens,
        "cache_write_input_tokens": usage.cache_write_input_tokens,
        "output_tokens": usage.output_tokens,
        "reasoning_output_tokens": usage.reasoning_output_tokens,
        "total_tokens": usage.total_tokens(),
        "is_empty": usage.is_empty(),
    })
}

fn time(value: Option<codex_sessions_collector::dart::DartDateTime>) -> Value {
    value.map_or(Value::Null, |value| Value::String(value.to_iso8601()))
}

/// The normalized view of one parsed file that the goldens record.
fn parity_view(path: &str) -> Value {
    let result = parse_file(path, ParserOptions::default());
    let session = match result {
        Err(error) => {
            let kind = match error.kind {
                codex_sessions_collector::codex::parser::ParseErrorKind::MalformedJson => {
                    "malformedJson"
                }
                codex_sessions_collector::codex::parser::ParseErrorKind::UnsupportedRoot => {
                    "unsupportedRoot"
                }
                codex_sessions_collector::codex::parser::ParseErrorKind::Io => "io",
            };
            return json!({"error": {"kind": kind, "line": error.line}});
        }
        Ok(success) => success.session,
    };
    json!({
        "internal_id": session.internal_id,
        "session_id": session.session_id,
        "thread_name": session.thread_name,
        "thread_source": session.thread_source,
        "parent_thread_id": session.parent_thread_id,
        "forked_from_id": session.forked_from_id,
        "history_base_thread_id": session.history_base_thread_id,
        "history_base_end_ordinal_exclusive": session.history_base_end_ordinal_exclusive,
        "history_base_end_byte_offset": session.history_base_end_byte_offset,
        "subagent_history_start_ordinal": session.subagent_history_start_ordinal,
        "usage_projection_status": session.usage_projection_status,
        "agent_nickname": session.agent_nickname,
        "agent_role": session.agent_role,
        "subagent_depth": session.subagent_depth,
        "source_type": session.source_type.wire_name(),
        "source_path": session.source_path,
        "source_file_unc_path": session.source_file_unc_path,
        "display_path": session.display_path,
        "platform_path": session.platform_path,
        "working_directory_display": session.working_directory_display,
        "working_directory_platform": session.working_directory_platform,
        "working_directory_unc": session.working_directory_unc,
        "title": session.title,
        "summary": session.summary,
        "started_at_utc": time(session.started_at_utc),
        "last_message_at_utc": time(session.last_message_at_utc),
        "model_ids": session.model_ids,
        "usage": usage_view(&session.usage),
        "last_turn_usage": usage_view(&session.last_turn_usage),
        "extra": session.extra,
        "messages": session.messages.iter().map(|message| json!({
            "index": message.index,
            "author_type": message.author_type.name(),
            "raw_type": message.raw_type,
            "created_at_utc": time(message.created_at_utc),
            "first_line": message.first_line,
            "content_plain": message.content_plain,
            "content_preview": message.content_preview,
            "content_truncated": message.content_truncated,
            "usage": usage_view(&message.usage),
            "model": message.model,
            "has_tool_calls": message.has_tool_calls,
            "has_error": message.has_error,
        })).collect::<Vec<_>>(),
        "tool_calls": session.tool_calls.iter().map(|tool| json!({
            "message_index": tool.message_index,
            "tool_index": tool.tool_index,
            "tool_name": tool.tool_name,
            "status": tool.status,
            "started_at_utc": time(tool.started_at_utc),
            "finished_at_utc": time(tool.finished_at_utc),
            "input_preview": tool.input_preview,
            "output_preview": tool.output_preview,
            "output_truncated": tool.output_truncated,
            "error_message": tool.error_message,
        })).collect::<Vec<_>>(),
        "usage_events": session.usage_events.iter().map(|event| json!({
            "source_record_ordinal": event.source_record_ordinal,
            "rollout_ordinal": event.rollout_ordinal,
            "turn_ordinal": event.turn_ordinal,
            "counter_epoch": event.counter_epoch,
            "occurred_at_utc": time(event.occurred_at_utc),
            "model": event.model,
            "working_directory": event.working_directory,
            "working_directory_unc": event.working_directory_unc,
            "usage": usage_view(&event.usage),
            "derivation": event.derivation,
            "branch_scope": event.branch_scope,
            "cumulative_usage": usage_view(&event.cumulative_usage),
            "event_fingerprint": event.event_fingerprint,
            "provider": event.provider,
            "request_input_tokens": event.request_input_tokens,
            "model_context_window": event.model_context_window,
        })).collect::<Vec<_>>(),
        "warnings": session.warnings.iter().map(|warning| json!({
            "code": warning.code,
            "record_type": warning.record_type,
            "payload_type": warning.payload_type,
            "message": warning.message,
        })).collect::<Vec<_>>(),
    })
}

fn first_difference(path: &str, expected: &Value, actual: &Value) -> Option<String> {
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in left {
                let other = right.get(key).unwrap_or(&Value::Null);
                if let Some(found) = first_difference(&format!("{path}.{key}"), value, other) {
                    return Some(found);
                }
            }
            right
                .keys()
                .find(|key| !left.contains_key(*key))
                .map(|key| format!("{path}.{key}: unexpected key"))
        }
        (Value::Array(left), Value::Array(right)) => {
            for (index, (value, other)) in left.iter().zip(right).enumerate() {
                if let Some(found) = first_difference(&format!("{path}[{index}]"), value, other) {
                    return Some(found);
                }
            }
            (left.len() != right.len())
                .then(|| format!("{path}: length {} != {}", left.len(), right.len()))
        }
        _ => (expected != actual).then(|| format!("{path}: expected {expected}, got {actual}")),
    }
}

#[test]
fn normalized_parser_output_matches_the_goldens() {
    let update = std::env::var("CODEX_PARITY_UPDATE").is_ok_and(|value| value == "1");
    let sessions = Path::new("../samples/collector-parity/sessions");
    let mut names: Vec<String> = std::fs::read_dir(sessions)
        .expect("parity fixtures")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(
        names.len() >= 10,
        "expected the parity fixture set, found {names:?}"
    );
    let mut failures = Vec::new();
    for name in &names {
        // IDs derived from the path depend on this relative form.
        let path = format!("../samples/collector-parity/sessions/{name}");
        let golden_path = format!("../samples/collector-parity/expected/{name}.json");
        let actual = parity_view(&path);
        if update {
            let text = serde_json::to_string_pretty(&actual).unwrap();
            std::fs::write(&golden_path, format!("{text}\n")).unwrap();
            continue;
        }
        let mut golden: Value = serde_json::from_str(
            &std::fs::read_to_string(&golden_path)
                .unwrap_or_else(|error| panic!("{golden_path}: {error}")),
        )
        .unwrap();
        // Goldens are recorded on Windows: a plain local file is the host's own
        // source, while a file that records its platform keeps "windows".
        let native = SourceType::native().wire_name();
        if golden["source_type"] == "windows" && actual["source_type"] == native {
            golden["source_type"] = json!(native);
        }
        if let Some(difference) = first_difference(name, &golden, &actual) {
            failures.push(difference);
        }
    }
    assert!(
        failures.is_empty(),
        "parity differences:\n{}",
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Separate-process ingestion into a viewer database

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn writer_versions_refuse_mismatched_or_missing_viewer_metadata_without_writes() {
    for key in [
        "writer_codex_parser_version",
        "writer_usage_cost_projection_version",
    ] {
        for recorded in [Some("999"), None] {
            let temp = TempDir::new("writer-version-refusal");
            let db = viewer_database(&temp);
            let conn = open(&db);
            conn.execute("delete from app_metadata where key = ?", [key])
                .unwrap();
            if let Some(value) = recorded {
                conn.execute(
                    "insert into app_metadata(key,value,updated_at_utc) values (?,?,'now')",
                    [key, value],
                )
                .unwrap();
            }
            let before = support::content_snapshot(&db);
            let input = temp.path().join("record.jsonl");
            std::fs::write(
                &input,
                serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(
                    support::sample_snapshot("must-not-write"),
                ))))
                .unwrap(),
            )
            .unwrap();
            let output = collector()
                .args(["apply", "--db"])
                .arg(&db)
                .arg("--input")
                .arg(&input)
                .output()
                .unwrap();
            let error = refused(&output);
            assert!(
                error.contains("parser") && error.contains("projection"),
                "{error}"
            );
            assert!(
                error.contains("collector") && error.contains("viewer"),
                "{error}"
            );
            assert!(error.contains(recorded.unwrap_or("missing")), "{error}");
            support::assert_same(&before, &support::content_snapshot(&db));
            assert_eq!(count(&conn, "select count(*) from scan_runs"), 0);
            assert_eq!(count(&conn, "select count(*) from sessions"), 0);
        }
    }
}

#[test]
fn writer_versions_are_rechecked_under_the_write_lock_between_batches() {
    use codex_sessions_collector::store::{OwnerMode, Store, StoreError};
    let temp = TempDir::new("writer-version-mid-scan");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let conn = open(&db);
    conn.execute("insert into app_metadata(key,value,updated_at_utc) values ('writer_codex_parser_version','999','now') on conflict(key) do update set value=excluded.value", []).unwrap();
    let result = store.apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
        support::sample_snapshot("later"),
    )))]);
    assert!(matches!(result, Err(StoreError::Refused(_))), "{result:?}");
    assert!(
        store.conn.is_autocommit(),
        "failed version guard must roll back"
    );
    assert_eq!(count(&conn, "select count(*) from sessions"), 0);
}

fn open(path: &Path) -> Connection {
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = Connection::open(path).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    conn.pragma_update(None, "foreign_keys", "on").unwrap();
    conn
}

#[test]
fn separate_process_scan_ingests_codex_history_with_the_viewer_closed() {
    let temp = TempDir::new("scan");
    let home = support::codex_home(
        &temp,
        &[
            "rich_session.jsonl",
            "subagent_session.jsonl",
            "no_session_id.jsonl",
        ],
    );
    std::fs::write(home.join("sessions").join("notes.txt"), "not a session").unwrap();
    let db = viewer_database(&temp);
    let output = collector()
        .args(["codex", "scan", "--json", "--no-wsl-projects", "--db"])
        .arg(&db)
        .args(["--windows-root"])
        .arg(&home)
        .args(["--wsl-root", ""])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["files_parsed"], 3);
    assert_eq!(report["sessions_written"], 3);
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where parse_status = 'available' and session_id is not null"
        ),
        2
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where id like 'source:%'"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from messages where session_id = 'session:parity-rich-001'"
        ),
        12
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from usage_events where session_row_id = 'session:parity-rich-001'"
        ),
        9
    );
    assert_eq!(
        count(
            &conn,
            "select count(distinct day_utc || '|' || model_key) from usage_session_daily where session_id = 'session:parity-rich-001'"
        ),
        count(
            &conn,
            "select count(*) from usage_cost_dirty_partitions where session_id = 'session:parity-rich-001'"
        )
    );
    assert!(count(&conn, "select count(*) from usage_cost_dirty_partitions") > 0);
    assert_eq!(
        count(
            &conn,
            "select count(*) from usage_session_daily where cost_status <> 'unknown' or estimated_cost_text is not null"
        ),
        0,
        "the collector must not price usage"
    );
    // Full-text search finds collected message and session text.
    assert_eq!(
        count(
            &conn,
            "select count(*) from message_search where message_search match 'parser'"
        ),
        2
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from session_search where session_search match 'shell'"
        ),
        1
    );
    // Unsupported files leave a hidden status row, like the viewer's scan.
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where scan_status = 'unsupported_format'"
        ),
        1
    );
    // Identity: every row belongs to this machine and harness.
    let machine: String = conn
        .query_row(
            "select value from app_metadata where key = 'machine_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count(
            &conn,
            &format!(
                "select count(*) from sessions where machine_id = '{machine}' and harness = 'codex'"
            )
        ),
        count(&conn, "select count(*) from sessions")
    );
}

#[test]
fn repeated_scans_skip_unchanged_files_and_never_duplicate_usage() {
    let temp = TempDir::new("repeat");
    let home = support::codex_home(
        &temp,
        &["rich_session.jsonl", "forked_legacy_session.jsonl"],
    );
    let db = viewer_database(&temp);
    let run = || {
        let output = support::scan(&db, &home, &["--json"]);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = run();
    assert_eq!(first["files_parsed"], 2);
    let snapshot = support::usage_snapshot(&db);
    let second = run();
    assert_eq!(second["files_parsed"], 0);
    assert_eq!(second["files_skipped"], 2);
    assert_eq!(support::usage_snapshot(&db), snapshot);
    let forced = support::scan(&db, &home, &["--json", "--force"]);
    assert!(forced.status.success());
    assert_eq!(
        support::usage_snapshot(&db),
        snapshot,
        "a forced reparse replaces, never adds"
    );
}

#[test]
fn appended_rollout_updates_messages_and_usage_in_place() {
    let temp = TempDir::new("append");
    let home = support::codex_home(&temp, &["subagent_session.jsonl"]);
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    let file = support::day_folder(&home).join("subagent_session.jsonl");
    let conn = open(&db);
    let before_messages = count(&conn, "select count(*) from messages");
    let before_events = count(&conn, "select count(*) from usage_events");
    drop(conn);
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str(concat!(
        r#"{"timestamp":"2026-09-02T09:10:00Z","type":"event_msg","payload":{"type":"agent_message","message":"appended answer"},"rollout_ordinal":8}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T09:10:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":400,"cached_input_tokens":10,"output_tokens":60,"reasoning_output_tokens":0,"total_tokens":460},"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":20,"reasoning_output_tokens":0,"total_tokens":120}}},"rollout_ordinal":9}"#,
        "\n"
    ));
    std::fs::write(&file, text).unwrap();
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    assert_eq!(
        count(&conn, "select count(*) from messages"),
        before_messages + 1
    );
    assert_eq!(
        count(&conn, "select count(*) from usage_events"),
        before_events + 1
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where session_id = 'parity-sub-002'"
        ),
        1
    );
}

/// Codex compresses older rollouts in place: `x.jsonl` becomes `x.jsonl.zst`.
/// The rescan reads the compressed copy and keeps one complete session.
#[test]
fn a_rollout_compressed_by_codex_is_read_and_stays_one_session() {
    let temp = TempDir::new("zstd");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    let snapshot = |conn: &Connection| {
        (
            count(conn, "select count(*) from sessions"),
            count(
                conn,
                "select count(*) from messages where session_id = 'session:parity-rich-001'",
            ),
            count(
                conn,
                "select count(*) from usage_events where session_row_id = 'session:parity-rich-001'",
            ),
        )
    };
    let before = snapshot(&open(&db));
    assert_eq!(before, (1, 12, 9));

    // As Codex does it: the compressed copy keeps the modification time and
    // is smaller. A scan between deleting and compressing (or one that runs
    // before this collector can read `.zst`) records the session missing.
    let plain = support::day_folder(&home).join("rich_session.jsonl");
    let bytes = std::fs::read(&plain).unwrap();
    let modified = std::fs::metadata(&plain).unwrap().modified().unwrap();
    std::fs::remove_file(&plain).unwrap();
    assert!(support::scan(&db, &home, &[]).status.success());
    let compressed_path = plain.with_extension("jsonl.zst");
    std::fs::write(
        &compressed_path,
        zstd::stream::encode_all(&bytes[..], 3).unwrap(),
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&compressed_path)
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let output = support::scan(&db, &home, &["--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["files_parsed"], 1, "{report}");
    let conn = open(&db);
    assert_eq!(snapshot(&conn), before);
    let (status, path): (String, String) = conn
        .query_row(
            "select scan_status, source_file_path from sessions where id = 'session:parity-rich-001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "available");
    assert!(path.ends_with("rich_session.jsonl.zst"), "{path}");
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where scan_status = 'unsupported_format'"
        ),
        0
    );
    drop(conn);
    // An unchanged compressed file is skipped like a plain one.
    let again: Value =
        serde_json::from_slice(&support::scan(&db, &home, &["--json"]).stdout).unwrap();
    assert_eq!(again["files_parsed"], 0, "{again}");
}

#[test]
fn a_damaged_compressed_rollout_is_a_parse_error() {
    let temp = TempDir::new("zstd-damaged");
    let home = support::codex_home(&temp, &[]);
    std::fs::create_dir_all(support::day_folder(&home)).unwrap();
    std::fs::write(
        support::day_folder(&home).join("damaged.jsonl.zst"),
        b"\x28\xb5\x2f\xfdnot zstd",
    )
    .unwrap();
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    assert_eq!(
        count(
            &open(&db),
            "select count(*) from sessions where scan_status = 'parse_error'"
        ),
        1
    );
}

#[test]
fn malformed_and_unreadable_sources_are_recorded_without_stopping_the_scan() {
    let temp = TempDir::new("malformed");
    let home = support::codex_home(
        &temp,
        &[
            "malformed_line.jsonl",
            "invalid_utf8.jsonl",
            "array_record.jsonl",
            "no_session_id.jsonl",
        ],
    );
    let db = viewer_database(&temp);
    let output = support::scan(&db, &home, &["--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["files_parsed"], 1);
    assert_eq!(report["files_failed"], 3);
    let statuses: Vec<String> = report["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(statuses.iter().filter(|s| *s == "parse_error").count(), 2);
    assert_eq!(
        statuses
            .iter()
            .filter(|s| *s == "unsupported_format")
            .count(),
        1
    );
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where parse_status = 'parse_error'"
        ),
        2
    );
    // A parse failure never removes previously collected content.
    let good = support::day_folder(&home).join("no_session_id.jsonl");
    std::fs::write(&good, "{\"type\": broken\n").unwrap();
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    assert_eq!(count(&conn, "select count(*) from messages"), 2);
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where parse_status = 'parse_error'"
        ),
        3
    );
}

/// Rewrites `path` with `text` of the same length and restores its time, so
/// only a collector that reads the file again can notice the change.
fn replace_keeping_size_and_time(path: &Path, text: &str) {
    let before = std::fs::metadata(path).unwrap();
    assert_eq!(
        before.len(),
        text.len() as u64,
        "the replacement must keep the size"
    );
    std::fs::write(path, text).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
}

#[test]
fn refresh_prioritizes_new_failures_and_distinguishes_retried_files() {
    let temp = TempDir::new("refresh-errors");
    let db = viewer_database(&temp);
    let home = support::codex_home(&temp, &["array_record.jsonl"]);
    for n in 0..110 {
        std::fs::write(
            support::day_folder(&home).join(format!("{n}.txt")),
            "ignored",
        )
        .unwrap();
    }
    let projects = temp.path().join("projects");
    let folder = projects.join("example");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("broken.jsonl");
    std::fs::write(&file, "{broken\n{}\n").unwrap();
    for repeated in [0, 1] {
        let output = support::scan(&db, &home, &["--json"]);
        assert!(output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["files_failed"], 1);
        if repeated == 0 {
            assert!(
                report["errors"][0]["path"]
                    .as_str()
                    .unwrap()
                    .ends_with("array_record.jsonl")
            );
        }
        assert_eq!(report["repeated_failures"], repeated);
        let output = collector()
            .args(["claude", "scan", "--no-wsl-projects", "--json", "--db"])
            .arg(&db)
            .arg("--claude-root")
            .arg(&projects)
            .output()
            .unwrap();
        assert!(output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["files_failed"], 1);
        assert_eq!(report["repeated_failures"], repeated);
        assert_eq!(report["cached_failures"], 0);
    }
}

#[test]
fn an_unchanged_malformed_rollout_is_not_read_again_until_it_changes() {
    let temp = TempDir::new("malformed-memo");
    let home = support::codex_home(&temp, &["malformed_line.jsonl"]);
    let db = viewer_database(&temp);
    let report = |extra: &[&str]| -> Value {
        let output = support::scan(&db, &home, &[&["--json"], extra].concat());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let first = report(&[]);
    assert_eq!(
        (
            first["files_parsed"].as_u64(),
            first["files_failed"].as_u64()
        ),
        (Some(0), Some(1))
    );
    let message = first["errors"][0]["message"].clone();
    assert_eq!(first["cached_failures"], 0);

    // Same size and time, now valid: the stored failure is reported unread.
    let file = support::day_folder(&home).join("malformed_line.jsonl");
    let text = std::fs::read_to_string(&file).unwrap();
    let repaired = text.replace("{\"type\": broken", "{\"type\":\"x\"}   ");
    replace_keeping_size_and_time(&file, &repaired);
    let unchanged = report(&[]);
    assert_eq!(
        (
            unchanged["files_parsed"].as_u64(),
            unchanged["files_failed"].as_u64()
        ),
        (Some(0), Some(1))
    );
    assert_eq!(unchanged["errors"][0]["message"], message);
    assert_eq!(unchanged["cached_failures"], 1);
    assert_eq!(
        count(
            &open(&db),
            "select count(*) from sessions where scan_status = 'parse_error'"
        ),
        1
    );

    // A forced reparse and a changed time both read the file again.
    assert_eq!(report(&["--force"])["files_parsed"].as_u64(), Some(1));
    replace_keeping_size_and_time(&file, &text);
    assert_eq!(
        report(&[])["files_failed"].as_u64(),
        Some(0),
        "the forced parse stored the valid revision"
    );
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
    let changed = report(&[]);
    assert_eq!(
        (
            changed["files_parsed"].as_u64(),
            changed["files_failed"].as_u64()
        ),
        (Some(0), Some(1))
    );
    assert_eq!(changed["errors"][0]["message"], message);
}

#[test]
fn a_claude_ingest_skips_subagent_transcripts_that_did_not_change() {
    let temp = TempDir::new("claude-subagent-skip");
    let root = support::claude_root(&temp);
    let db = viewer_database(&temp);
    let project = root.join("F--fixtures-claude-project");
    let main = project.join("11111111-2222-4333-8444-555555555555.jsonl");
    let subagent = project
        .join("11111111-2222-4333-8444-555555555555")
        .join("subagents")
        .join("agent-a1b2c3.jsonl");
    let ingest = || {
        let output = collector()
            .args(["claude", "ingest", "--db"])
            .arg(&db)
            .arg(&main)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let subagent_rows = || {
        support::rows(
            &open(&db),
            "select session_id, scan_status, message_count from sessions
             where harness = 'claude' and session_id like '%:agent-%'",
        )
    };
    ingest();
    let stored = subagent_rows();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(stored[0]["scan_status"], "available");

    // Unreadable as JSON, same size and time: a reread would fail it.
    let text = std::fs::read_to_string(&subagent).unwrap();
    replace_keeping_size_and_time(&subagent, &"x".repeat(text.len()));
    ingest();
    assert_eq!(subagent_rows(), stored);

    // A changed subagent transcript is read again.
    let first_line = text.lines().next().unwrap().to_owned() + "\n";
    std::fs::write(&subagent, &first_line).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&subagent)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
    ingest();
    let reread = subagent_rows();
    assert_eq!(reread.len(), 1, "{reread:?}");
    assert_ne!(reread[0]["message_count"], stored[0]["message_count"]);
}

#[test]
fn deleted_rollouts_become_missing_but_keep_their_history() {
    let temp = TempDir::new("missing");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    std::fs::remove_file(support::day_folder(&home).join("rich_session.jsonl")).unwrap();
    let output = support::scan(&db, &home, &["--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["sessions_missing"], 1);
    let conn = open(&db);
    let (scan_status, source_state): (String, String) = conn
        .query_row(
            "select scan_status, source_state from sessions where id = 'session:parity-rich-001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (scan_status.as_str(), source_state.as_str()),
        ("missing", "missing")
    );
    assert_eq!(count(&conn, "select count(*) from messages"), 12);
}

#[test]
fn an_unchanged_rescan_rewrites_no_session_rows_and_records_a_complete_scan() {
    let temp = TempDir::new("quiet");
    let home = support::codex_home(&temp, &["rich_session.jsonl", "subagent_session.jsonl"]);
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    let complete: String = conn
        .query_row(
            "select value from app_metadata where key = 'codex_scan.completed_parser_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        complete,
        codex_sessions_collector::codex::parser::PARSER_VERSION.to_string()
    );
    conn.execute_batch(
        "create table session_updates(id text not null);
         create trigger count_session_updates after update on sessions
         begin insert into session_updates values (new.id); end;",
    )
    .unwrap();
    drop(conn);

    let output = support::scan(&db, &home, &["--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["files_skipped"], 2);
    let conn = open(&db);
    assert_eq!(
        count(&conn, "select count(*) from session_updates"),
        0,
        "an unchanged file must not rewrite its session row"
    );
    drop(conn);

    std::fs::remove_file(support::day_folder(&home).join("rich_session.jsonl")).unwrap();
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where id = 'session:parity-rich-001' and scan_status = 'missing'"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "select count(distinct id) from session_updates where id <> 'session:parity-rich-001'"
        ),
        0
    );
}

#[test]
fn a_reparse_rewrites_only_changed_messages_and_keeps_search_consistent() {
    let temp = TempDir::new("message-diff");
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("rollout-diff.jsonl");
    let write = |texts: &[&str]| {
        let mut lines = vec![
            r#"{"timestamp":"2026-09-03T10:00:00Z","type":"session_meta","payload":{"id":"diff-001","timestamp":"2026-09-03T10:00:00Z","cwd":"C:\\nonexistent\\diff"}}"#.to_owned(),
        ];
        for (index, text) in texts.iter().enumerate() {
            let kind = if index % 2 == 0 {
                "user_message"
            } else {
                "agent_message"
            };
            lines.push(format!(
                r#"{{"timestamp":"2026-09-03T10:00:0{}Z","type":"event_msg","payload":{{"type":"{kind}","message":"{text}"}}}}"#,
                index + 1
            ));
        }
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    };
    let db = viewer_database(&temp);
    let scan = || {
        let output = support::scan(&db, &home, &["--force"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let ids = || -> Vec<(i64, i64)> {
        let conn = open(&db);
        let mut statement = conn
            .prepare("select message_index, id from messages order by message_index")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let matches = |term: &str| {
        count(
            &open(&db),
            &format!("select count(*) from message_search where message_search match '{term}'"),
        )
    };
    let consistent = || {
        open(&db)
            .execute(
                // `rank = 1` also compares the index with the message text.
                "insert into message_search(message_search, rank) values('integrity-check', 1)",
                [],
            )
            .expect("the search index matches the stored messages");
    };

    write(&["alpha question", "bravo answer"]);
    scan();
    let first = ids();
    assert_eq!(first.len(), 2);
    consistent();

    write(&["alpha question", "bravo answer", "charlie followup"]);
    scan();
    let appended = ids();
    assert_eq!(
        &appended[..2],
        &first[..],
        "unchanged messages keep their rows"
    );
    assert_eq!(matches("charlie"), 1);
    consistent();

    write(&["alpha question", "delta answer", "charlie followup"]);
    scan();
    let edited = ids();
    assert_eq!(edited, appended, "a changed message is updated in place");
    assert_eq!(matches("bravo"), 0);
    assert_eq!(matches("delta"), 1);
    assert_eq!(matches("answer"), 1, "words both texts share stay indexed");
    consistent();

    write(&["alpha question"]);
    scan();
    assert_eq!(ids(), first[..1].to_vec());
    assert_eq!(matches("charlie") + matches("delta"), 0);
    assert_eq!(matches("alpha"), 1);
    consistent();
}

#[test]
fn a_reparse_of_unchanged_content_trusts_its_stored_rows() {
    let temp = TempDir::new("digest");
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("rollout-digest.jsonl");
    let write = |texts: &[&str]| {
        let mut lines = vec![
            r#"{"timestamp":"2026-09-03T10:00:00Z","type":"session_meta","payload":{"id":"digest-001","timestamp":"2026-09-03T10:00:00Z","cwd":"C:\\nonexistent\\digest"}}"#.to_owned(),
        ];
        for (index, text) in texts.iter().enumerate() {
            lines.push(format!(
                r#"{{"timestamp":"2026-09-03T10:00:0{}Z","type":"event_msg","payload":{{"type":"user_message","message":"{text}"}}}}"#,
                index + 1
            ));
        }
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    };
    let db = viewer_database(&temp);
    let scan = |args: &[&str]| {
        let output = support::scan(&db, &home, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let state = || -> (String, String) {
        open(&db)
            .query_row(
                "select s.content_hash, m.content_plain from sessions s
                 join messages m on m.session_id = s.id and m.message_index = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };

    write(&["first question"]);
    scan(&[]);
    let (digest, text) = state();
    assert_eq!(digest.len(), 64, "the parse records a digest of its rows");
    assert_eq!(text, "first question");

    // The collector is the only writer of these rows, so while the digest
    // matches it does not read them back: an edit it did not make survives a
    // forced reparse of the unchanged file.
    open(&db)
        .execute("update messages set content_plain = 'edited outside'", [])
        .unwrap();
    scan(&["--force"]);
    assert_eq!(state(), (digest.clone(), "edited outside".to_owned()));

    // A changed file gets a new digest and its rows are compared again.
    write(&["first question", "second question"]);
    scan(&[]);
    let (changed, restored) = state();
    assert_ne!(changed, digest);
    assert_eq!(restored, "first question");
    assert_eq!(count(&open(&db), "select count(*) from messages"), 2);
}

#[test]
fn rewriting_a_message_keeps_its_tool_calls_linked() {
    let temp = TempDir::new("tool-links");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    let links = || -> Vec<(i64, Option<i64>, Option<i64>)> {
        let conn = open(&db);
        let mut statement = conn
            .prepare(
                "select t.tool_index, t.message_id, m.message_index
                 from tool_calls t left join messages m on m.id = t.message_id
                 order by t.tool_index",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let before = links();
    let linked = before
        .iter()
        .find_map(|(_, message_id, _)| *message_id)
        .expect("the fixture links a tool call to a message");
    // Pretend the stored text is stale, so the reparse must rewrite that
    // message row; the cascade removes its tool calls on the way.
    open(&db)
        .execute(
            "update messages set content_plain = 'stale text' where id = ?",
            [linked],
        )
        .unwrap();
    assert!(support::scan(&db, &home, &["--force"]).status.success());
    assert_eq!(links(), before);
}

#[test]
fn new_usage_rebuilds_and_reprices_only_the_changed_days() {
    let temp = TempDir::new("daily-diff");
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("rollout-daily.jsonl");
    let token_count = |time: &str, total: u64, last: u64| {
        format!(
            r#"{{"timestamp":"{time}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total},"cached_input_tokens":0,"output_tokens":1,"reasoning_output_tokens":0,"total_tokens":{}}},"last_token_usage":{{"input_tokens":{last},"cached_input_tokens":0,"output_tokens":1,"reasoning_output_tokens":0,"total_tokens":{}}}}}}}}}"#,
            total + 1,
            last + 1
        )
    };
    let mut lines = vec![
        r#"{"timestamp":"2026-09-03T10:00:00Z","type":"session_meta","payload":{"id":"daily-001","timestamp":"2026-09-03T10:00:00Z","cwd":"C:\\nonexistent\\daily"}}"#.to_owned(),
        r#"{"timestamp":"2026-09-03T10:00:01Z","type":"turn_context","payload":{"cwd":"C:\\nonexistent\\daily","model":"model-a"}}"#.to_owned(),
        r#"{"timestamp":"2026-09-03T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"day one"}}"#.to_owned(),
        token_count("2026-09-03T10:00:03Z", 100, 100),
        r#"{"timestamp":"2026-09-04T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"day two"}}"#.to_owned(),
        token_count("2026-09-04T10:00:03Z", 150, 50),
    ];
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &["--force"]).status.success());
    let conn = open(&db);
    assert_eq!(
        count(&conn, "select count(*) from usage_session_daily"),
        2,
        "one row per day"
    );
    // Repricing ran: nothing is waiting, and each row carries a marker.
    conn.execute_batch(
        "delete from usage_cost_dirty_partitions;
         update usage_session_daily set updated_at_utc = 'priced-' || day_utc;",
    )
    .unwrap();
    drop(conn);

    lines.push(token_count("2026-09-04T11:00:00Z", 170, 20));
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    assert!(support::scan(&db, &home, &["--force"]).status.success());
    let conn = open(&db);
    let dirty: Vec<String> = conn
        .prepare("select day_utc from usage_cost_dirty_partitions order by day_utc")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        dirty,
        ["2026-09-04"],
        "only the changed day waits for repricing"
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from usage_session_daily where updated_at_utc = 'priced-2026-09-03'"
        ),
        1,
        "the unchanged day keeps its priced row"
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from (
               select strftime('%Y-%m-%d', occurred_at_utc) day, coalesce(model, '') model,
                 path_context_id, branch_scope, sum(input_tokens) input, sum(output_tokens) output
               from usage_events group by 1, 2, 3, 4
               except
               select day_utc, model_key, path_context_id, branch_scope, input_tokens, output_tokens
               from usage_session_daily)"
        ),
        0,
        "daily rows match the events"
    );
    assert_eq!(
        count(
            &conn,
            "select input_tokens from usage_session_daily where day_utc = '2026-09-04'"
        ),
        70
    );
}

#[test]
fn a_scan_with_an_unreachable_root_does_not_claim_completeness() {
    let temp = TempDir::new("incomplete");
    let db = viewer_database(&temp);
    let output = collector()
        .args(["codex", "scan", "--json", "--no-wsl-projects", "--db"])
        .arg(&db)
        .arg("--windows-root")
        .arg(temp.path().join("no-such-codex-home"))
        .args(["--wsl-root", ""])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from app_metadata where key = 'codex_scan.completed_parser_version'"
        ),
        0
    );
}

#[test]
fn a_single_file_ingest_matches_a_scan_of_that_file() {
    let temp = TempDir::new("single");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let scanned = viewer_database(&temp);
    assert!(support::scan(&scanned, &home, &[]).status.success());
    let single_db = temp.path().join("single.sqlite");
    support::create_viewer_database(&single_db);
    let file = support::day_folder(&home).join("rich_session.jsonl");
    let output = collector()
        .args(["codex", "ingest", "--no-wsl-projects", "--db"])
        .arg(&single_db)
        .arg("--windows-root")
        .arg(&home)
        .args(["--wsl-root", ""])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    support::assert_same(
        &support::content_snapshot(&scanned),
        &support::content_snapshot(&single_db),
    );
}

// ---------------------------------------------------------------------------
// Concurrency, interruption, and recovery under SQLite locking

#[test]
fn concurrent_collectors_and_viewer_writes_serialize_through_sqlite() {
    let temp = TempDir::new("concurrent");
    let names: Vec<String> = (0..60).map(|i| format!("generated-{i:03}.jsonl")).collect();
    let home = support::codex_home(&temp, &[]);
    for name in &names {
        support::write_generated_session(&support::day_folder(&home).join(name), name, 40);
    }
    let db = viewer_database(&temp);
    let mut children: Vec<std::process::Child> = (0..3)
        .map(|_| {
            support::scan_command(&db, &home, &["--parser-workers", "2"])
                .spawn()
                .unwrap()
        })
        .collect();
    // A viewer-style mutation keeps committing while the collectors run.
    let conn = open(&db);
    for round in 0..40 {
        conn.execute_batch("begin immediate").unwrap();
        conn.execute(
            "insert into app_metadata (key, value, updated_at_utc) values ('viewer_probe', ?, 'now')
             on conflict(key) do update set value = excluded.value",
            [round.to_string()],
        )
        .unwrap();
        conn.execute_batch("commit").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for child in &mut children {
        let status = child.wait().unwrap();
        assert!(status.success());
    }
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where parse_status = 'available'"
        ),
        60
    );
    assert_eq!(count(&conn, "select count(*) from usage_events"), 60 * 40);
    assert_eq!(
        count(
            &conn,
            "select cast(value as integer) from app_metadata where key = 'viewer_probe'"
        ),
        39
    );
    let check: String = conn
        .query_row("pragma integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}

#[test]
fn an_interrupted_scan_converges_on_the_next_run() {
    let temp = TempDir::new("interrupt");
    let home = support::codex_home(&temp, &[]);
    for i in 0..400 {
        let name = format!("interrupt-{i:03}.jsonl");
        support::write_generated_session(&support::day_folder(&home).join(&name), &name, 30);
    }
    let reference = temp.path().join("reference.sqlite");
    support::create_viewer_database(&reference);
    assert!(support::scan(&reference, &home, &[]).status.success());

    let db = viewer_database(&temp);
    let mut child = support::scan_command(&db, &home, &["--parser-workers", "1"])
        .spawn()
        .unwrap();
    // Kill it only after the first batch committed, so the run is really cut
    // off in the middle.
    let watcher = open(&db);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while count(&watcher, "select count(*) from sessions") == 0 {
        assert!(std::time::Instant::now() < deadline, "no batch committed");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    drop(watcher);
    let _ = child.kill();
    let _ = child.wait();
    let conn = open(&db);
    let partial = count(&conn, "select count(*) from sessions");
    assert!(partial > 0);
    let check: String = conn
        .query_row("pragma integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    drop(conn);
    assert!(
        partial < 400,
        "the scan finished before it could be interrupted"
    );
    assert!(support::scan(&db, &home, &[]).status.success());
    support::assert_same(
        &support::content_snapshot(&reference),
        &support::content_snapshot(&db),
    );
}

#[test]
fn a_busy_database_fails_the_batch_cleanly_and_the_rerun_completes() {
    let temp = TempDir::new("busy");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    let holder = open(&db);
    holder.execute_batch("begin exclusive").unwrap();
    let output = support::scan_command(&db, &home, &[])
        .env("CODEX_SESSIONS_COLLECTOR_BUSY_TIMEOUT_MS", "200")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("locked"));
    holder.execute_batch("rollback").unwrap();
    drop(holder);
    assert_eq!(count(&open(&db), "select count(*) from messages"), 0);
    assert!(support::scan(&db, &home, &[]).status.success());
    assert_eq!(count(&open(&db), "select count(*) from messages"), 12);
}

// ---------------------------------------------------------------------------
// Database ownership and schema refusal

fn refused(output: &std::process::Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(3),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn refuses_databases_it_does_not_own_or_cannot_write_safely() {
    let temp = TempDir::new("refuse");
    let home = support::codex_home(&temp, &["no_session_id.jsonl"]);

    // Missing viewer database: never created by the collector.
    let missing = temp.path().join("absent.sqlite");
    assert!(refused(&support::scan(&missing, &home, &[])).contains("Start the viewer once"));
    assert!(!missing.exists());

    // Older schema: the viewer must upgrade it.
    let older = temp.path().join("older.sqlite");
    support::create_database_at_version(&older, 17);
    assert!(
        refused(&support::scan(&older, &home, &[])).contains("Open the viewer once to upgrade")
    );

    // Newer schema than this collector knows.
    let newer = viewer_database(&temp);
    open(&newer)
        .execute(
            "insert into schema_version (version, filename, checksum, applied_at_utc, success) values (999, '999_future.sql', 'x', 'now', 1)",
            [],
        )
        .unwrap();
    assert!(
        refused(&support::scan(&newer, &home, &[])).contains("newer than this collector supports")
    );

    // A pending viewer usage migration.
    let pending = temp.path().join("pending.sqlite");
    support::create_viewer_database(&pending);
    open(&pending)
        .execute(
            "insert into app_metadata (key, value, updated_at_utc) values ('usage_migration_bootstrap', '{}', 'now')",
            [],
        )
        .unwrap();
    assert!(refused(&support::scan(&pending, &home, &[])).contains("migrating this database"));
    let running = temp.path().join("running.sqlite");
    support::create_viewer_database(&running);
    support::insert_running_usage_migration(&running);
    assert!(refused(&support::scan(&running, &home, &[])).contains("has not finished"));

    // Foreign owners in both directions.
    let viewer_owned = temp.path().join("viewer-owned.sqlite");
    support::create_viewer_database(&viewer_owned);
    let output = collector()
        .args(["codex", "scan", "--no-wsl-projects", "--standalone"])
        .arg(&viewer_owned)
        .arg("--windows-root")
        .arg(&home)
        .args(["--wsl-root", ""])
        .output()
        .unwrap();
    assert!(refused(&output).contains("belongs to the viewer"));
    let collector_owned = temp.path().join("collector-owned.sqlite");
    let output = collector()
        .args(["codex", "scan", "--no-wsl-projects", "--standalone"])
        .arg(&collector_owned)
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
    assert!(
        refused(&support::scan(&collector_owned, &home, &[]))
            .contains("owned by a standalone collector")
    );
    // Nothing was written to any refused database.
    for path in [&older, &pending, &running, &viewer_owned] {
        assert_eq!(count(&open(path), "select count(*) from sessions"), 0);
    }
}

#[test]
fn a_standalone_collector_creates_and_then_reuses_its_own_database() {
    let temp = TempDir::new("standalone");
    let home = support::codex_home(
        &temp,
        &["rich_session.jsonl", "forked_legacy_session.jsonl"],
    );
    let db = temp.path().join("nested").join("collector.sqlite");
    for _ in 0..2 {
        let output = collector()
            .args([
                "codex",
                "scan",
                "--json",
                "--no-wsl-projects",
                "--standalone",
            ])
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
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["owner"], "collector");
    }
    let conn = open(&db);
    let owner: String = conn
        .query_row(
            "select value from app_metadata where key = 'database_owner'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, "collector");
    assert_eq!(
        count(
            &conn,
            "select max(version) from schema_version where success = 1"
        ),
        codex_sessions_collector::store::schema::SUPPORTED_SCHEMA_VERSION
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where parse_status = 'available'"
        ),
        2
    );
}

// ---------------------------------------------------------------------------
// Identity migration and the contract

#[test]
fn identity_migration_is_additive_and_preserves_local_annotations() {
    let temp = TempDir::new("identity");
    let db = temp.path().join("v17.sqlite");
    support::create_database_at_version(&db, 17);
    let conn = open(&db);
    conn.execute_batch(
        "insert into projects (name, is_active, created_at_utc, updated_at_utc) values ('Mine', 1, 'now', 'now');
         insert into sessions (id, session_id, source_type, source_file_path, display_path, platform_path,
           scan_status, parse_status, is_pinned, project_override, project_id, project_name_snapshot,
           eval_ready, eval_notes, created_at_utc, updated_at_utc)
         values ('session:old', 'old', 'windows', 'C:\\a.jsonl', 'C:\\a.jsonl', 'C:\\a.jsonl',
           'available', 'available', 1, 1, 1, 'Mine', 1, 'keep me', 'now', 'now');
         insert into tags (name, created_at_utc, updated_at_utc) values ('important', 'now', 'now');
         insert into session_tags (session_id, tag_id, created_at_utc) values ('session:old', 1, 'now');",
    )
    .unwrap();
    let before: Vec<Value> = support::rows(&conn, "select * from sessions");
    let migration = codex_sessions_collector::store::schema::MIGRATIONS
        .iter()
        .find(|migration| migration.version == 18)
        .unwrap();
    conn.execute_batch(migration.sql).unwrap();
    let after: Vec<Value> = support::rows(&conn, "select * from sessions");
    assert_eq!(after.len(), 1);
    let machine: String = conn
        .query_row(
            "select value from app_metadata where key = 'machine_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(machine.len(), 32);
    for (key, value) in before[0].as_object().unwrap() {
        assert_eq!(&after[0][key], value, "column {key} changed");
    }
    assert_eq!(after[0]["harness"], "codex");
    assert_eq!(after[0]["machine_id"], machine.as_str());
    assert_eq!(count(&conn, "select count(*) from session_tags"), 1);
    // New rows from any writer get the machine ID without knowing it.
    conn.execute(
        "insert into sessions (id, source_type, source_file_path, display_path, platform_path,
           created_at_utc, updated_at_utc) values ('session:new', 'windows', 'x', 'x', 'x', 'now', 'now')",
        [],
    )
    .unwrap();
    let new_machine: String = conn
        .query_row(
            "select machine_id from sessions where id = 'session:new'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(new_machine, machine);
}

#[test]
fn conditional_usage_fields_round_trip_through_the_contract() {
    let temp = TempDir::new("contract");
    let db = viewer_database(&temp);
    let mut snapshot = support::sample_snapshot("claude-like-1");
    snapshot.harness = "example".to_owned();
    snapshot.usage_events[0].provider = Some("anthropic".to_owned());
    snapshot.usage_events[0].request_input_tokens = Some(180_000);
    snapshot.usage_events[0].model_context_window = Some(200_000);
    snapshot.usage_events[0].billable_units =
        Some(serde_json::from_value(json!({"web_search_requests": 2, "image_inputs": 1})).unwrap());
    snapshot.usage_events[0].usage.cache_write_input_tokens = Some(1200);
    snapshot.usage_events[1].usage = contract::UsageRecord {
        input_tokens: Some(5),
        output_tokens: None,
        ..contract::UsageRecord::default()
    };
    let lines = [
        serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(
            snapshot.clone(),
        ))))
        .unwrap(),
    ];
    let input = temp.path().join("records.jsonl");
    std::fs::write(&input, lines.join("\n")).unwrap();
    let output = collector()
        .args(["apply", "--json", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = open(&db);
    let row: (String, i64, i64, String) = conn
        .query_row(
            "select provider, request_input_tokens, model_context_window, billable_units_json
             from usage_event_inputs where session_row_id = 'example:session:claude-like-1' and source_record_ordinal = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(row.0, "anthropic");
    assert_eq!((row.1, row.2), (180_000, 200_000));
    assert_eq!(
        serde_json::from_str::<Value>(&row.3).unwrap(),
        json!({"web_search_requests": 2, "image_inputs": 1})
    );
    let cache_write: i64 = conn
        .query_row(
            "select cache_write_input_tokens from usage_events where session_row_id = 'example:session:claude-like-1' and source_record_ordinal = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cache_write, 1200);
    // Unknown inputs stay absent instead of becoming zero-valued evidence.
    assert_eq!(
        count(
            &conn,
            "select count(*) from usage_event_inputs where session_row_id = 'example:session:claude-like-1' and source_record_ordinal = 2"
        ),
        0
    );
    let harness: String = conn
        .query_row(
            "select harness from sessions where id = 'example:session:claude-like-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(harness, "example");
}

#[test]
fn contract_rejects_unsupported_versions_and_malformed_records_before_writing() {
    let temp = TempDir::new("contract-reject");
    let db = viewer_database(&temp);
    let good = serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(
        support::sample_snapshot("good"),
    ))))
    .unwrap();
    let cases = [
        good.replace("\"version\":2", "\"version\":99"),
        good.replace("codex-sessions-viewer.ingest", "other.contract"),
        good.replace(
            "\"branch_scope\":\"local\"",
            "\"branch_scope\":\"sideways\"",
        ),
        good.replace("\"kind\":\"session_snapshot\"", "\"kind\":\"mystery\""),
        "{not json".to_owned(),
    ];
    for case in cases {
        let input = temp.path().join("bad.jsonl");
        std::fs::write(&input, format!("{good}\n{case}\n")).unwrap();
        let output = collector()
            .args(["apply", "--db"])
            .arg(&db)
            .arg("--input")
            .arg(&input)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{case}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("line 2"));
    }
    assert_eq!(count(&open(&db), "select count(*) from sessions"), 0);
    // Unknown fields are tolerated.
    let extended = good.replacen(
        "\"harness\":\"codex\"",
        "\"harness\":\"codex\",\"future_field\":{\"x\":1}",
        1,
    );
    let input = temp.path().join("extended.jsonl");
    std::fs::write(&input, extended).unwrap();
    let output = collector()
        .args(["apply", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(count(&open(&db), "select count(*) from sessions"), 1);
}

#[test]
fn parse_emits_contract_records_that_apply_like_a_scan() {
    let temp = TempDir::new("parse-apply");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let scanned = viewer_database(&temp);
    assert!(support::scan(&scanned, &home, &[]).status.success());
    let file = support::day_folder(&home).join("rich_session.jsonl");
    let parsed = collector()
        .args(["codex", "parse", "--windows-root"])
        .arg(&home)
        .args(["--wsl-root", ""])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        parsed.status.success(),
        "{}",
        String::from_utf8_lossy(&parsed.stderr)
    );
    let applied_db = temp.path().join("applied.sqlite");
    support::create_viewer_database(&applied_db);
    let mut child = collector()
        .args(["apply", "--db"])
        .arg(&applied_db)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&parsed.stdout)
        .unwrap();
    assert!(child.wait().unwrap().success());
    // Project names are resolved after the scan; statuses come from scan outcomes.
    let conn = open(&applied_db);
    assert_eq!(count(&conn, "select count(*) from messages"), 12);
    let mut scanned_content = support::content_snapshot_without_projects(&scanned);
    let mut applied_content = support::content_snapshot_without_projects(&applied_db);
    // Parser receipts and producer authority are local metadata. The digest
    // includes the writer's authority so an otherwise identical replay can clear it.
    let digest = |content: &Value| content["sessions"][0]["content_hash"].clone();
    assert_ne!(digest(&scanned_content), digest(&applied_content));
    for (content, parsed_locally) in [(&mut scanned_content, true), (&mut applied_content, false)] {
        for row in content["sessions"].as_array_mut().unwrap() {
            let row = row.as_object_mut().unwrap();
            let identity = row.remove("parse_options_hash").unwrap();
            assert_eq!(identity.is_string(), parsed_locally);
            if !parsed_locally {
                assert!(identity.is_null());
            }
            row.remove("content_hash");
        }
        let expected = if parsed_locally {
            json!("local_parser")
        } else {
            Value::Null
        };
        for row in content["messages"].as_array_mut().unwrap() {
            assert_eq!(
                row.as_object_mut()
                    .unwrap()
                    .remove("provenance_producer")
                    .unwrap(),
                expected
            );
        }
    }
    support::assert_same(&scanned_content, &applied_content);
}

#[test]
fn the_cli_reports_usage_errors_with_exit_code_two() {
    let output = collector()
        .args(["codex", "scan", "--frobnicate"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let output = collector().args(["codex", "ingest"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let output = collector().arg("version").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains(&format!(
        "schema {}",
        codex_sessions_collector::store::schema::SUPPORTED_SCHEMA_VERSION
    )));
}

// ---------------------------------------------------------------------------
// Review follow-ups: ownership re-checks, machine identity, harness scoping

#[test]
fn a_viewer_migration_started_mid_collection_stops_further_writes() {
    use codex_sessions_collector::store::{OwnerMode, Store, StoreError};
    let temp = TempDir::new("mid-migration");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            support::sample_snapshot("before"),
        )))])
        .unwrap();
    // A newer viewer starts its startup migration between two batches.
    open(&db)
        .execute(
            "insert into app_metadata (key, value, updated_at_utc) values ('usage_migration_bootstrap', '{}', 'now')",
            [],
        )
        .unwrap();
    let result = store.apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
        support::sample_snapshot("after"),
    )))]);
    assert!(
        matches!(result, Err(StoreError::Unavailable(_))),
        "{result:?}"
    );
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where session_id = 'after'"
        ),
        0
    );
    // A schema change is refused the same way.
    conn.execute_batch(
        "delete from app_metadata where key = 'usage_migration_bootstrap';
         insert into schema_version (version, filename, checksum, applied_at_utc, success)
         values (999, '999_future.sql', 'x', 'now', 1);",
    )
    .unwrap();
    let result = store.apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
        support::sample_snapshot("later"),
    )))]);
    assert!(matches!(result, Err(StoreError::Refused(_))), "{result:?}");
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where session_id = 'later'"
        ),
        0
    );
}

#[test]
fn records_from_another_machine_are_refused_instead_of_relabelled() {
    let temp = TempDir::new("foreign-machine");
    let db = viewer_database(&temp);
    let mut snapshot = support::sample_snapshot("foreign");
    snapshot.machine_id = Some("0123456789abcdef0123456789abcdef".to_owned());
    let input = temp.path().join("foreign.jsonl");
    std::fs::write(
        &input,
        serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(snapshot)))).unwrap(),
    )
    .unwrap();
    let output = collector()
        .args(["apply", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&input)
        .output()
        .unwrap();
    assert!(refused(&output).contains("another machine"));
    assert_eq!(count(&open(&db), "select count(*) from sessions"), 0);
    // The database's own machine ID is accepted.
    let machine: String = open(&db)
        .query_row(
            "select value from app_metadata where key = 'machine_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut snapshot = support::sample_snapshot("local");
    snapshot.machine_id = Some(machine);
    std::fs::write(
        &input,
        serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(snapshot)))).unwrap(),
    )
    .unwrap();
    let output = collector()
        .args(["apply", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn source_statuses_only_touch_their_own_harness() {
    let temp = TempDir::new("status-harness");
    let db = viewer_database(&temp);
    let snapshot = support::sample_snapshot("codex-owned");
    let path = snapshot.source.path.clone();
    let status = |harness: &str, path: &str| {
        serde_json::to_string(&Envelope::new(Record::SourceStatus(
            contract::SourceStatus {
                harness: harness.to_owned(),
                path: path.to_owned(),
                environment: Some("windows".to_owned()),
                status: "parse_error".to_owned(),
                state: "active".to_owned(),
                message: None,
            },
        )))
        .unwrap()
    };
    let lines = [
        serde_json::to_string(&Envelope::new(Record::SessionSnapshot(Box::new(snapshot)))).unwrap(),
        status("example", &path),
        status("example", "C:\\synthetic\\example-only.jsonl"),
    ];
    let input = temp.path().join("statuses.jsonl");
    std::fs::write(&input, lines.join("\n")).unwrap();
    let output = collector()
        .args(["apply", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = open(&db);
    let codex_status: (String, String) = conn
        .query_row(
            "select scan_status, parse_status from sessions where id = 'session:codex-owned'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        codex_status,
        ("available".to_owned(), "available".to_owned())
    );
    let placeholders = support::rows(
        &conn,
        "select id, harness, parse_status from sessions where id like '%source-status:%' order by id",
    );
    assert_eq!(placeholders.len(), 2);
    for row in &placeholders {
        assert_eq!(row["harness"], "example");
        assert!(
            row["id"]
                .as_str()
                .unwrap()
                .starts_with("example:source-status:")
        );
        assert_eq!(row["parse_status"], "parse_error");
    }
}

#[test]
fn source_status_ids_follow_host_path_case_sensitivity() {
    let temp = TempDir::new("status-case");
    let db = viewer_database(&temp);
    let lines: Vec<String> = ["/synthetic/Case.jsonl", "/synthetic/case.jsonl"]
        .into_iter()
        .map(|path| {
            serde_json::to_string(&Envelope::new(Record::SourceStatus(
                contract::SourceStatus {
                    harness: "codex".to_owned(),
                    path: path.to_owned(),
                    environment: Some(SourceType::native().wire_name().to_owned()),
                    status: "parse_error".to_owned(),
                    state: "active".to_owned(),
                    message: None,
                },
            )))
            .unwrap()
        })
        .collect();
    let input = temp.path().join("statuses.jsonl");
    std::fs::write(&input, lines.join("\n")).unwrap();
    let output = collector()
        .args(["apply", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ids: Vec<String> = support::rows(
        &open(&db),
        "select id from sessions where id like 'source-status:%' order by id",
    )
    .iter()
    .map(|row| row["id"].as_str().unwrap().to_owned())
    .collect();
    if cfg!(target_os = "linux") {
        // Case-variant files are two files here, so they keep two rows.
        assert_eq!(
            ids,
            [
                r"source-status:\synthetic\Case.jsonl",
                r"source-status:\synthetic\case.jsonl"
            ]
        );
    } else if cfg!(windows) {
        // Windows keeps its case-insensitive ids, so no migration is needed.
        assert_eq!(ids, [r"source-status:\synthetic\case.jsonl"]);
    }
}

// ---------------------------------------------------------------------------
// Writer version agreement per harness

fn snapshot_for(harness: &str, session_id: &str, parser_version: i64) -> contract::SessionSnapshot {
    let mut snapshot = support::sample_snapshot(session_id);
    snapshot.harness = harness.to_owned();
    snapshot.session.parser_version = parser_version;
    snapshot
}

fn apply_snapshot(
    store: &codex_sessions_collector::store::Store,
    snapshot: contract::SessionSnapshot,
) -> Result<(), String> {
    store
        .apply(vec![Envelope::new(Record::SessionSnapshot(Box::new(
            snapshot,
        )))])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn set_metadata(conn: &Connection, key: &str, value: Option<&str>) {
    conn.execute("delete from app_metadata where key = ?", [key])
        .unwrap();
    if let Some(value) = value {
        conn.execute(
            "insert into app_metadata(key,value,updated_at_utc) values (?,?,'now')",
            [key, value],
        )
        .unwrap();
    }
}

#[test]
fn each_harness_is_gated_only_by_its_own_parser_version() {
    use codex_sessions_collector::claude::parser::CLAUDE_PARSER_VERSION;
    use codex_sessions_collector::codex::parser::PARSER_VERSION;
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = TempDir::new("writer-version-harness");
    let db = viewer_database(&temp);
    let conn = open(&db);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();

    // A viewer from another Codex parser release refuses Codex rows only.
    set_metadata(&conn, "writer_codex_parser_version", Some("999"));
    let refused =
        apply_snapshot(&store, snapshot_for("codex", "codex-a", PARSER_VERSION)).unwrap_err();
    assert!(
        refused.contains("codex") && refused.contains("999"),
        "{refused}"
    );
    apply_snapshot(
        &store,
        snapshot_for("claude", "claude-a", CLAUDE_PARSER_VERSION),
    )
    .unwrap();
    apply_snapshot(&store, snapshot_for("example", "example-a", 7)).unwrap();

    // A viewer that does not know the Claude parser refuses Claude rows only.
    set_metadata(
        &conn,
        "writer_codex_parser_version",
        Some(&PARSER_VERSION.to_string()),
    );
    set_metadata(&conn, "writer_claude_parser_version", None);
    let refused = apply_snapshot(
        &store,
        snapshot_for("claude", "claude-b", CLAUDE_PARSER_VERSION),
    )
    .unwrap_err();
    assert!(
        refused.contains("claude") && refused.contains("missing"),
        "{refused}"
    );
    apply_snapshot(&store, snapshot_for("codex", "codex-b", PARSER_VERSION)).unwrap();

    // Every harness's usage becomes cost rows: the cost version gates all.
    set_metadata(
        &conn,
        "writer_claude_parser_version",
        Some(&CLAUDE_PARSER_VERSION.to_string()),
    );
    set_metadata(&conn, "writer_usage_cost_projection_version", Some("999"));
    for (harness, version) in [
        ("codex", PARSER_VERSION),
        ("claude", CLAUDE_PARSER_VERSION),
        ("example", 7),
    ] {
        let refused = apply_snapshot(
            &store,
            snapshot_for(harness, &format!("{harness}-c"), version),
        )
        .unwrap_err();
        assert!(
            refused.contains("projection") && refused.contains("999"),
            "{refused}"
        );
    }
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where session_id in ('codex-a','claude-b','codex-c','claude-c','example-c')"
        ),
        0
    );
    assert_eq!(count(&conn, "select count(*) from sessions"), 3);
}

#[test]
fn claude_subagent_usage_is_reconciled_against_the_claude_parser_version() {
    use codex_sessions_collector::claude::parser::CLAUDE_PARSER_VERSION;
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = TempDir::new("claude-legacy-reconcile");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let parent = snapshot_for("claude", "claude-parent", CLAUDE_PARSER_VERSION);
    let mut child = snapshot_for("claude", "claude-child", CLAUDE_PARSER_VERSION);
    child.source.path = "C:\\synthetic\\claude-child.jsonl".to_owned();
    child.session.parent_thread_id = Some("claude-parent".to_owned());
    // The child's first event repeats the parent's history.
    child.usage_events[0].event_fingerprint = parent.usage_events[0].event_fingerprint.clone();
    apply_snapshot(&store, parent).unwrap();
    apply_snapshot(&store, child).unwrap();
    let conn = open(&db);
    let status: String = conn
        .query_row(
            "select usage_projection_status from sessions where id = 'claude:session:claude-child'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "complete", "not legacy_pending");
    let scopes = support::rows(
        &conn,
        "select branch_scope from usage_events where session_row_id = 'claude:session:claude-child' order by source_record_ordinal",
    );
    assert_eq!(
        scopes,
        [
            json!({"branch_scope": "inherited"}),
            json!({"branch_scope": "local"})
        ]
    );
}

#[test]
fn child_usage_scope_follows_the_history_shared_with_its_parent() {
    use codex_sessions_collector::codex::parser::PARSER_VERSION;
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = TempDir::new("legacy-shared-prefix");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let parent = snapshot_for("codex", "fork-parent", PARSER_VERSION);
    let parent_fingerprints: Vec<String> = parent
        .usage_events
        .iter()
        .map(|event| event.event_fingerprint.clone())
        .collect();
    apply_snapshot(&store, parent).unwrap();
    // Each child's fingerprints: `Some(n)` repeats the parent's n-th event,
    // `None` is the child's own event.
    // (session, shared parent event per child event, status, scopes)
    type Case = (
        &'static str,
        &'static [Option<usize>],
        &'static str,
        &'static [&'static str],
    );
    let cases: [Case; 3] = [
        ("fork-within", &[Some(0)], "complete", &["inherited"]),
        (
            "fork-beyond",
            &[Some(0), Some(1), None],
            "complete",
            &["inherited", "inherited", "local"],
        ),
        (
            "fork-diverged",
            &[None, Some(1)],
            "ambiguous",
            &["ambiguous", "ambiguous"],
        ),
    ];
    for (session_id, events, _, _) in cases {
        let mut child = snapshot_for("codex", session_id, PARSER_VERSION);
        child.source.path = format!("C:\\synthetic\\{session_id}.jsonl");
        child.session.forked_from_id = Some("fork-parent".to_owned());
        let template = child.usage_events[0].clone();
        child.usage_events = events
            .iter()
            .enumerate()
            .map(|(position, shared)| {
                let mut event = template.clone();
                event.source_record_ordinal = position as i64 + 1;
                event.event_fingerprint = match shared {
                    Some(index) => parent_fingerprints[*index].clone(),
                    None => codex_sessions_collector::dart::sha256_hex(
                        format!("{session_id}-own-{position}").as_bytes(),
                    ),
                };
                event
            })
            .collect();
        apply_snapshot(&store, child).unwrap();
    }
    let conn = open(&db);
    for (session_id, _, status, scopes) in cases {
        let id = format!("session:{session_id}");
        let stored: String = conn
            .query_row(
                "select usage_projection_status from sessions where id = ?",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, status, "{session_id}");
        let stored: Vec<String> = conn
            .prepare(
                "select branch_scope from usage_events where session_row_id = ?
                 order by source_record_ordinal",
            )
            .unwrap()
            .query_map([&id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(stored, scopes, "{session_id}");
    }
}

// ---------------------------------------------------------------------------
// The session change journal

fn revision(conn: &Connection) -> i64 {
    count(
        conn,
        "select revision from session_change_state where id = 1",
    )
}

#[test]
fn repricing_does_not_journal_sessions_but_token_changes_and_renames_do() {
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = TempDir::new("journal-precision");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    apply_snapshot(&store, support::sample_snapshot("journal")).unwrap();
    let conn = open(&db);
    let journaled = |conn: &Connection| {
        count(
            conn,
            "select revision from session_changes where session_id = 'session:journal'",
        )
    };
    let start = revision(&conn);
    assert!(count(&conn, "select count(*) from usage_session_daily") > 0);
    conn.execute(
        "update usage_session_daily set cost_projection_version = cost_projection_version + 1,
           updated_at_utc = 'later'",
        [],
    )
    .unwrap();
    assert_eq!(revision(&conn), start, "a reprice is not a session change");

    conn.execute(
        "update usage_session_daily set input_tokens = input_tokens + 1, total_tokens = total_tokens + 1",
        [],
    )
    .unwrap();
    assert!(revision(&conn) > start);
    assert_eq!(journaled(&conn), revision(&conn));

    conn.execute(
        "insert into tags (name, created_at_utc, updated_at_utc) values ('old tag', 'now', 'now')",
        [],
    )
    .unwrap();
    conn.execute(
        "insert into session_tags (session_id, tag_id, created_at_utc)
         select 'session:journal', id, 'now' from tags where name = 'old tag'",
        [],
    )
    .unwrap();
    let before_rename = revision(&conn);
    conn.execute(
        "update tags set name = 'new tag' where name = 'old tag'",
        [],
    )
    .unwrap();
    assert!(revision(&conn) > before_rename);
    assert_eq!(journaled(&conn), revision(&conn));
    let before_color = revision(&conn);
    conn.execute("update tags set color = 'red'", []).unwrap();
    assert_eq!(revision(&conn), before_color);

    let project: i64 = conn
        .query_row(
            "select coalesce(project_id, detected_project_id) from sessions where id = 'session:journal'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let before_project = revision(&conn);
    conn.execute(
        "update projects set name = 'renamed project' where id = ?",
        [project],
    )
    .unwrap();
    assert!(revision(&conn) > before_project);
    assert_eq!(journaled(&conn), revision(&conn));
}

// ---------------------------------------------------------------------------
// Session cache repair and project backfill, owned by the collector

struct RepairFixture {
    temp: TempDir,
    home: std::path::PathBuf,
    db: std::path::PathBuf,
}

impl RepairFixture {
    fn new(label: &str) -> Self {
        let temp = TempDir::new(label);
        let home = temp.path().join(".codex");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(home.join("archived_sessions")).unwrap();
        let db = viewer_database(&temp);
        Self { temp, home, db }
    }

    fn file(&self, relative: &str) -> String {
        let path = self.home.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        path.to_string_lossy().into_owned()
    }

    fn insert(&self, id: &str, session_id: Option<&str>, path: &str, parser_version: i64) -> i64 {
        let conn = open(&self.db);
        conn.execute(
            "insert into sessions (id, session_id, source_type, source_file_path, display_path,
               platform_path, source_state, parser_version, created_at_utc, updated_at_utc)
             values (?, ?, 'windows', ?, ?, ?, 'active', ?, '2026-07-27T09:00:00Z', '2026-07-27T09:00:00Z')",
            rusqlite::params![id, session_id, path, path, path, parser_version],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn roots(&self) -> Vec<codex_sessions_collector::codex::scanner::ScanRoot> {
        codex_sessions_collector::codex::scanner::session_scan_roots(
            self.home.to_str().unwrap(),
            codex_sessions_collector::codex::parser::SourceType::Windows,
        )
    }

    fn repair(
        &self,
        discovery_complete: bool,
        cancelled: bool,
    ) -> codex_sessions_collector::store::cache_repair::RepairReport {
        use codex_sessions_collector::store::{OwnerMode, Store, cache_repair};
        #[cfg(debug_assertions)]
        let audit = codex_sessions_collector::store::write_budget::audit::WriteAudit::start();
        let store = Store::open(&self.db, OwnerMode::Viewer).unwrap();
        let report = cache_repair::run(
            &store,
            &self.roots(),
            discovery_complete,
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(cancelled)),
            &mut |_| Ok(true),
        )
        .unwrap();
        #[cfg(debug_assertions)]
        audit.assert_complete();
        report
    }

    fn ids(&self) -> Vec<String> {
        let conn = open(&self.db);
        let mut statement = conn.prepare("select id from sessions order by id").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn backups(&self) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(self.temp.path().join("backups"))
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn completed(&self) -> bool {
        count(
            &open(&self.db),
            "select count(*) from app_metadata where key = 'session_cache_repair.v3.completed'",
        ) == 1
    }
}

#[test]
fn cache_repair_audits_categories_and_deletes_only_allowlisted_legacy_rows() {
    let fixture = RepairFixture::new("repair-categories");
    let active = fixture.file("sessions/canonical.jsonl");
    let archived = fixture.file("archived_sessions/relocated.jsonl");
    let plugin = fixture.file("plugins/cache/artifact.json");
    let canonical = fixture.insert("session:canonical", Some("canonical"), &active, 2);
    let relocated = fixture.insert("session:relocated", Some("relocated"), &archived, 2);
    let fallback = fixture.insert(&format!("source:{active}"), None, &active, 1);
    let protected_fallback = fixture.insert(&format!("source-status:{active}"), None, &active, 1);
    let legacy = fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    let unresolved = fixture.insert(&format!("source:{plugin}.protected"), None, &plugin, 1);
    let conn = open(&fixture.db);
    conn.execute(
        "update sessions set is_pinned = 1 where rowid in (?, ?)",
        [protected_fallback, unresolved],
    )
    .unwrap();

    let report = fixture.repair(true, false);
    assert_eq!(report.status, "completed");
    assert_eq!(report.reason_code, "completed");
    assert_eq!(report.deleted_rows, 2);
    assert_eq!(
        serde_json::to_value(&report.categories).unwrap(),
        json!({"canonical": 1, "relocated": 1, "fallback_duplicate": 2,
               "legacy_non_session_artifact": 1, "unresolved": 1})
    );
    let manifest = support::rows(
        &conn,
        "select session_rowid, category, reason_code, delete_eligible
         from session_cache_repair_manifest order by session_rowid",
    );
    assert_eq!(
        manifest,
        [
            json!({"session_rowid": canonical, "category": "canonical", "reason_code": "stable_active_session", "delete_eligible": 0}),
            json!({"session_rowid": relocated, "category": "relocated", "reason_code": "stable_archived_session", "delete_eligible": 0}),
            json!({"session_rowid": fallback, "category": "fallback_duplicate", "reason_code": "canonical_path_match_empty_legacy", "delete_eligible": 1}),
            json!({"session_rowid": protected_fallback, "category": "fallback_duplicate", "reason_code": "canonical_path_match_requires_reconciliation", "delete_eligible": 0}),
            json!({"session_rowid": legacy, "category": "legacy_non_session_artifact", "reason_code": "allowlisted_non_session_namespace", "delete_eligible": 1}),
            json!({"session_rowid": unresolved, "category": "unresolved", "reason_code": "protected_viewer_metadata", "delete_eligible": 0}),
        ]
    );
    // The manifest holds no paths or session content.
    let text: String = conn
        .query_row(
            "select group_concat(row_fingerprint || category || reason_code) from session_cache_repair_manifest",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!text.contains(fixture.home.to_str().unwrap()) && !text.contains("canonical.jsonl"));

    let ids = fixture.ids();
    assert!(!ids.contains(&format!("source:{active}")));
    assert!(!ids.contains(&format!("source:{plugin}")));
    assert_eq!(ids.len(), 4);
    assert!(fixture.completed());
    // A verified backup holds the deleted rows.
    let backups = fixture.backups();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        backups[0].file_name().unwrap().to_string_lossy(),
        report.backup_file.clone().unwrap()
    );
    assert_eq!(
        count(&open(&backups[0]), "select count(*) from sessions"),
        6
    );
    // Deleted rows leave tombstones for viewers following the journal.
    assert_eq!(
        count(
            &conn,
            "select count(*) from session_changes where deleted = 1"
        ),
        2
    );
    assert_eq!(fixture.repair(true, false).status, "already_completed");
}

#[test]
fn cache_repair_waits_for_complete_discovery_and_never_mutates_when_cancelled() {
    let fixture = RepairFixture::new("repair-gates");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);

    let report = fixture.repair(false, false);
    assert_eq!(
        (report.status, report.reason_code),
        ("postponed", "root_discovery_incomplete")
    );
    let report = fixture.repair(true, true);
    assert_eq!(
        (report.status, report.reason_code),
        ("postponed", "cancelled")
    );
    assert_eq!(fixture.ids().len(), 1);
    assert!(!fixture.completed());
    assert!(fixture.backups().is_empty());

    let report = fixture.repair(true, false);
    assert_eq!((report.status, report.deleted_rows), ("completed", 1));
    assert!(fixture.ids().is_empty());
}

#[test]
fn cache_repair_protects_rows_owning_content_and_completes_without_a_backup() {
    let fixture = RepairFixture::new("repair-protects");
    let plugin = fixture.file("plugins/owned.json");
    let id = format!("source:{plugin}");
    fixture.insert(&id, None, &plugin, 1);
    open(&fixture.db)
        .execute(
            "insert into messages (session_id, message_index, author_type, content_preview,
               created_at_db_utc, updated_at_db_utc)
             values (?, 0, 'user', '', 'now', 'now')",
            [&id],
        )
        .unwrap();
    let report = fixture.repair(true, false);
    assert_eq!(
        (report.status, report.reason_code, report.deleted_rows),
        ("completed", "no_changes", 0)
    );
    assert_eq!(fixture.ids(), [id]);
    assert!(fixture.backups().is_empty());
    assert_eq!(
        count(
            &open(&fixture.db),
            "select count(*) from session_cache_repair_manifest where reason_code = 'owns_messages'"
        ),
        1
    );
}

#[test]
fn scans_run_the_cache_repair_after_complete_discovery_and_report_it() {
    let fixture = RepairFixture::new("repair-scan");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    // A scan repairs rows of the host's own source type.
    open(&fixture.db)
        .execute(
            "update sessions set source_type = ?",
            [SourceType::native().wire_name()],
        )
        .unwrap();
    let malformed = fixture.home.join("sessions").join("gate.jsonl");
    std::fs::write(&malformed, "{ malformed").unwrap();
    let scan = |fixture: &RepairFixture| -> Value {
        let output = support::scan(&fixture.db, &fixture.home, &["--json"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    // A file that fails to parse under a reachable root does not make
    // discovery incomplete. A failing repair is postponed; the scan still succeeds.
    open(&fixture.db)
        .execute_batch(
            "create trigger fail_repair before insert on session_cache_repair_manifest
             begin select raise(abort, 'injected audit failure'); end;",
        )
        .unwrap();
    let report = scan(&fixture);
    assert_eq!(report["cache_repair"]["status"], "postponed");
    assert_eq!(
        report["cache_repair"]["reason_code"],
        "unexpected_repair_error"
    );

    open(&fixture.db)
        .execute_batch("drop trigger fail_repair")
        .unwrap();
    let report = scan(&fixture);
    assert_eq!(report["cache_repair"]["status"], "completed");
    assert_eq!(report["cache_repair"]["deleted_rows"], 1);
    assert!(fixture.completed());
    let report = scan(&fixture);
    assert_eq!(report["cache_repair"]["status"], "already_completed");
    assert!(malformed.exists());
}

#[test]
fn scans_postpone_the_cache_repair_while_a_codex_home_is_unreachable() {
    let fixture = RepairFixture::new("repair-unreachable");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    let moved = fixture.temp.path().join("moved-home");
    std::fs::rename(&fixture.home, &moved).unwrap();
    let output = support::scan(&fixture.db, &fixture.home, &["--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["cache_repair"]["reason_code"],
        "root_discovery_incomplete"
    );
    assert_eq!(fixture.ids().len(), 1);
}

impl RepairFixture {
    fn audit_id(&self) -> Option<String> {
        open(&self.db)
            .query_row(
                "select min(audit_id) from session_cache_repair_manifest",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Age the retry marker past the backoff, as if a day had passed.
    fn age_attempt(&self) {
        let changed = open(&self.db)
            .execute(
                "update app_metadata
                 set value = json_set(value, '$.attempted_at_utc', '2000-01-01T00:00:00.000Z')
                 where key = 'session_cache_repair.v3.attempt'",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "a retry marker must exist");
    }

    /// Replace the backup folder with a file so every backup fails.
    fn block_backups(&self, blocked: bool) {
        let path = self.temp.path().join("backups");
        if blocked {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::write(&path, "not a folder").unwrap();
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[test]
fn a_failed_repair_backs_off_until_the_inputs_change_or_a_day_passes() {
    let fixture = RepairFixture::new("repair-backoff");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    fixture.block_backups(true);

    let report = fixture.repair(true, false);
    assert_eq!(
        (report.status, report.reason_code),
        ("postponed", "backup_failed")
    );
    let audit = fixture.audit_id().unwrap();
    // The next refresh repeats neither the audit nor the backup.
    let report = fixture.repair(true, false);
    assert_eq!(
        (report.status, report.reason_code),
        ("postponed", "backoff")
    );

    // After the backoff the repair runs again, but an unchanged audit is not
    // rewritten.
    fixture.age_attempt();
    let report = fixture.repair(true, false);
    assert_eq!(report.reason_code, "backup_failed");
    assert_eq!(fixture.audit_id().unwrap(), audit);

    // Changed inputs retry at once.
    let other = fixture.file("plugins/other.json");
    fixture.insert(&format!("source:{other}"), None, &other, 1);
    fixture.block_backups(false);
    let report = fixture.repair(true, false);
    assert_eq!((report.status, report.deleted_rows), ("completed", 2));
    assert_eq!(
        count(
            &open(&fixture.db),
            "select count(*) from app_metadata where key = 'session_cache_repair.v3.attempt'"
        ),
        0
    );
}

#[test]
fn a_repair_killed_during_its_backup_deletes_the_orphan_and_retries_after_the_backoff() {
    let fixture = RepairFixture::new("repair-killed");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    // The first attempt records its marker; the process then "dies" and leaves
    // a partial backup behind.
    fixture.block_backups(true);
    fixture.repair(true, false);
    fixture.block_backups(false);
    let backups = fixture.temp.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let stem = fixture
        .db
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let orphan = backups.join(format!(
        "{stem}.pre-session-cache-repair-v3.repair-3-1-1.sqlite"
    ));
    std::fs::write(&orphan, "partial").unwrap();
    std::fs::write(backups.join("unrelated.sqlite"), "keep").unwrap();

    let report = fixture.repair(true, false);
    assert_eq!(
        (report.status, report.reason_code),
        ("postponed", "backoff")
    );
    assert!(!orphan.exists(), "the orphaned backup is deleted");
    assert!(backups.join("unrelated.sqlite").exists());

    fixture.age_attempt();
    let report = fixture.repair(true, false);
    assert_eq!((report.status, report.deleted_rows), ("completed", 1));
    let names: Vec<String> = fixture
        .backups()
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&report.backup_file.clone().unwrap()));
    // The completed repair's backup is kept on later runs.
    assert_eq!(fixture.repair(true, false).status, "already_completed");
    assert_eq!(fixture.backups().len(), 2);
}

#[test]
fn an_unrelated_foreign_key_violation_does_not_block_the_repair() {
    let fixture = RepairFixture::new("repair-unrelated-fk");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    let conn = open(&fixture.db);
    conn.execute_batch(
        "pragma foreign_keys = off;
         insert into messages (session_id, message_index, author_type, content_preview,
           created_at_db_utc, updated_at_db_utc)
         values ('session:gone', 0, 'user', '', 'now', 'now');
         pragma foreign_keys = on;",
    )
    .unwrap();
    let report = fixture.repair(true, false);
    assert_eq!(
        (report.status, report.reason_code, report.deleted_rows),
        ("completed", "completed", 1)
    );
}

#[test]
fn cache_repair_leaves_claude_rows_with_source_ids_alone() {
    let fixture = RepairFixture::new("repair-claude");
    let plugin = fixture.file("plugins/legacy.json");
    let codex = format!("source:{plugin}");
    let claude = format!("source:{plugin}.claude");
    fixture.insert(&codex, None, &plugin, 1);
    fixture.insert(&claude, None, &plugin, 1);
    open(&fixture.db)
        .execute(
            "update sessions set harness = 'claude' where id = ?",
            [&claude],
        )
        .unwrap();
    let report = fixture.repair(true, false);
    assert_eq!((report.status, report.deleted_rows), ("completed", 1));
    assert_eq!(fixture.ids(), [claude]);
}

/// A scan through the library, counting the writer leases it asks for and
/// noting whether a repair backup existed when each lease was granted.
fn coordinated_scan(db: &Path, home: &Path) -> (usize, Vec<bool>) {
    use codex_sessions_collector::codex::scanner::{ScanOptions, session_scan_roots};
    use codex_sessions_collector::codex::{self, CollectionBatching, parser::SourceType};
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};
    let store = Store::open(db, OwnerMode::Viewer).unwrap();
    let options = ScanOptions {
        roots: session_scan_roots(home.to_str().unwrap(), SourceType::Windows),
        mapper: PathMapper::new(String::new()),
        parser: ParserOptions::default(),
        parser_workers: 1,
        wsl_root_retry_delays: vec![],
        thread_names: std::collections::HashMap::new(),
        force: false,
    };
    let backups = db.parent().unwrap().join("backups");
    let mut leases = 0;
    let mut backup_seen = Vec::new();
    codex::collect_coordinated(
        &store,
        &options,
        false,
        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        |_, _| {},
        |acquire| {
            if acquire {
                leases += 1;
                backup_seen.push(
                    std::fs::read_dir(&backups).is_ok_and(|mut entries| entries.next().is_some()),
                );
            }
            Ok(true)
        },
        CollectionBatching::default(),
    )
    .unwrap();
    (leases, backup_seen)
}

#[test]
fn scans_ask_for_a_placeholder_cleanup_lease_only_when_there_is_something_to_clean() {
    let temp = TempDir::new("placeholder-lease");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    coordinated_scan(&db, &home);
    let (clean, _) = coordinated_scan(&db, &home);
    open(&db)
        .execute_batch("update sessions set summary = 'auto'")
        .unwrap();
    let (dirty, _) = coordinated_scan(&db, &home);
    assert_eq!(dirty, clean + 1);
}

#[test]
fn the_repair_backup_is_taken_between_writer_leases() {
    let fixture = RepairFixture::new("repair-lease");
    let plugin = fixture.file("plugins/legacy.json");
    fixture.insert(&format!("source:{plugin}"), None, &plugin, 1);
    let (_, backup_seen) = coordinated_scan(&fixture.db, &fixture.home);
    assert!(fixture.completed());
    // The last lease deletes the rows; the backup already existed when it was
    // granted, and no earlier lease saw it.
    assert_eq!(backup_seen.last(), Some(&true));
    let seen = backup_seen.iter().filter(|seen| **seen).count();
    assert_eq!(seen, 1, "{backup_seen:?}");
}

/// `tool_calls.message_id` of every stored call, as the `message_index` of
/// the message it links (the message that preceded the call).
fn tool_call_origins(conn: &Connection, session: &str) -> Vec<Option<i64>> {
    let mut statement = conn
        .prepare(
            "select m.message_index from tool_calls tc
             left join messages m on m.id = tc.message_id
             where tc.session_id = ? order by tc.tool_index",
        )
        .unwrap();
    statement
        .query_map([session], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn stored_codex_tool_calls_link_the_message_that_preceded_them() {
    for fixture in ["rich_session.jsonl", "legacy_session.json"] {
        let temp = TempDir::new("codex-tool-links");
        let home = support::codex_home(&temp, &[fixture]);
        let db = viewer_database(&temp);
        let output = support::scan(&db, &home, &[]);
        assert!(output.status.success());
        let parsed = parse_file(
            support::day_folder(&home).join(fixture).to_str().unwrap(),
            ParserOptions::default(),
        )
        .unwrap()
        .session;
        assert!(!parsed.tool_calls.is_empty(), "{fixture}");
        // The parser's `message_index` is the index of the next message after
        // the call; the stored link is the last message before it.
        let expected: Vec<Option<i64>> = parsed
            .tool_calls
            .iter()
            .map(|tool| {
                parsed
                    .messages
                    .iter()
                    .map(|message| message.index)
                    .filter(|index| *index < tool.message_index)
                    .max()
            })
            .collect();
        assert!(expected.iter().any(Option::is_some), "{fixture}");
        let conn = open(&db);
        let session: String = conn
            .query_row("select id from sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tool_call_origins(&conn, &session), expected, "{fixture}");
    }
}

#[test]
fn stored_claude_tool_calls_link_the_message_that_issued_them() {
    use codex_sessions_collector::codex::parser::SourceType;
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = TempDir::new("claude-tool-links");
    let db = viewer_database(&temp);
    let transcript = temp.path().join("c-1.jsonl");
    let lines = [
        json!({"type": "user", "sessionId": "c-1", "timestamp": "2026-09-24T10:00:00Z",
               "message": {"role": "user", "content": "list files"}}),
        json!({"type": "assistant", "sessionId": "c-1", "timestamp": "2026-09-24T10:00:01Z",
               "message": {"model": "claude-x", "content": [
                   {"type": "text", "text": "Listing."},
                   {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}}),
        json!({"type": "user", "sessionId": "c-1", "timestamp": "2026-09-24T10:00:01Z",
               "message": {"role": "user", "content": [
                   {"type": "tool_result", "tool_use_id": "t1", "content": "a.txt"}]}}),
        json!({"type": "assistant", "sessionId": "c-1", "timestamp": "2026-09-24T10:00:02Z",
               "message": {"model": "claude-x", "content": [{"type": "text", "text": "Done."}]}}),
    ];
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&transcript, text).unwrap();
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    codex_sessions_collector::claude::collect_file(
        &store,
        &transcript,
        SourceType::Windows,
        &PathMapper::new(String::new()),
        &codex_sessions_collector::claude::parser::ClaudeOptions::default(),
    )
    .unwrap();
    let conn = open(&db);
    let session: String = conn
        .query_row("select id from sessions", [], |row| row.get(0))
        .unwrap();
    // Messages: 0 "list files", 1 "Listing." (issued the call), 2 "Done.".
    assert_eq!(tool_call_origins(&conn, &session), [Some(1)]);
}

#[test]
fn scans_backfill_projects_and_clean_placeholders_the_viewer_no_longer_writes() {
    let temp = TempDir::new("backfill");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    let output = support::scan(&db, &home, &[]);
    assert!(output.status.success());
    let conn = open(&db);
    let project: String = conn
        .query_row("select project_name_snapshot from sessions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(!project.is_empty());
    conn.execute_batch(
        "update sessions set detected_project_id = null, project_id = null,
           project_name_snapshot = null, project_override = 0,
           title = '# AGENTS.md instructions', summary = 'auto';
         update session_search set project_name = '', title = '# AGENTS.md instructions', summary = 'auto';",
    )
    .unwrap();
    // The file is unchanged, so only the scan's maintenance touches the row.
    let output = support::scan(&db, &home, &[]);
    assert!(output.status.success());
    let row = support::rows(
        &conn,
        "select s.title, s.summary, s.project_name_snapshot, s.project_override,
           s.detected_project_id is not null as detected, f.project_name, f.title as search_title
         from sessions s join session_search f on f.rowid = s.rowid",
    );
    assert_eq!(
        row,
        [
            json!({"title": null, "summary": null, "project_name_snapshot": project,
                "project_override": 0, "detected": 1, "project_name": project, "search_title": ""})
        ]
    );
}

/// T-172: reloading one WSL session keeps a project a resolver really found
/// while the working directory is unchanged, so the ingest does not wait for a
/// cold WSL start. A folder-name fallback or a changed directory is resolved
/// again. The resolver is a recording fake: no test here reaches `wsl.exe`.
#[test]
fn a_wsl_reingest_reuses_only_a_project_a_resolver_found() {
    use codex_sessions_collector::codex::scanner::{ScanOptions, ScanRoot};
    use codex_sessions_collector::codex::{self, parser::SourceType};
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};
    use std::cell::RefCell;
    use std::collections::HashMap;
    let temp = TempDir::new("wsl-reingest");
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("wsl-session.jsonl");
    let write_session = |directory: &str| {
        support::write_generated_session(&file, "wsl-reingest", 3);
        let text = std::fs::read_to_string(&file)
            .unwrap()
            .replace(r"C:\\nonexistent\\generated", directory);
        std::fs::write(&file, text).unwrap();
    };
    let repo = "/home/dev/t172-no-such-dir/repo-root/app";
    let other = "/home/dev/t172-no-such-dir/other";
    write_session(repo);
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let options = ScanOptions {
        roots: vec![],
        mapper: PathMapper::new(String::new()),
        parser: ParserOptions::default(),
        parser_workers: 1,
        wsl_root_retry_delays: vec![],
        thread_names: HashMap::new(),
        force: true,
    };
    let root = ScanRoot {
        path: file.to_string_lossy().into_owned(),
        availability_root_path: None,
        source_type: SourceType::Wsl,
        source_state: "active",
    };
    let asked: RefCell<Vec<String>> = RefCell::new(Vec::new());
    // Ingest with a fake resolver that knows `answers` and records the paths.
    let ingest = |answers: &[(&str, &str)]| {
        let answers: HashMap<String, String> = answers
            .iter()
            .map(|(path, name)| ((*path).to_owned(), (*name).to_owned()))
            .collect();
        codex::collect_file_with(&store, &options, &root, |paths| {
            // A cold distro can take seconds. Another connection must
            // already see this session and its current working directory.
            let visible: String = open(&db)
                .query_row(
                    "select working_directory_display from sessions",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(visible, paths[0]);
            asked.borrow_mut().extend(paths.iter().cloned());
            paths
                .iter()
                .filter_map(|path| Some((path.clone(), answers.get(path)?.clone())))
                .collect()
        })
        .unwrap();
        std::mem::take(&mut *asked.borrow_mut())
    };
    let conn = open(&db);
    let project = || {
        support::rows(
            &conn,
            "select detected.name as detected, s.project_refined as refined,
                    s.project_override as manual, s.project_name_snapshot as shown,
                    f.project_name as search
             from sessions s
             left join projects detected on detected.id = s.detected_project_id
             join session_search f on f.rowid = s.rowid",
        )
    };
    let state = |name: &str, refined: i64| json!({"detected": name, "refined": refined, "manual": 0, "shown": name, "search": name});

    // A new row is resolved, and the git root is marked.
    assert_eq!(ingest(&[(repo, "repo-root")]), [repo]);
    assert_eq!(project(), [state("repo-root", 1)]);
    // Same directory, marked: reused without asking.
    assert_eq!(ingest(&[]), Vec::<String>::new());
    assert_eq!(project(), [state("repo-root", 1)]);

    // A manual project stays, and the marked name is still reused.
    conn.execute_batch(
        "insert into projects (name, description, is_active, created_at_utc, updated_at_utc)
           values ('Manual', '', 1, '2026-09-27T00:00:00.000Z', '2026-09-27T00:00:00.000Z');
         update sessions set project_override = 1,
           project_id = (select id from projects where name = 'Manual'),
           project_name_snapshot = 'Manual';",
    )
    .unwrap();
    assert_eq!(ingest(&[]), Vec::<String>::new());
    assert_eq!(
        project(),
        [json!({"detected": "repo-root", "refined": 1, "manual": 1,
            "shown": "Manual", "search": "Manual"})]
    );
    conn.execute("update sessions set project_override = 0", [])
        .unwrap();
    conn.execute(
        "update sessions set project_name_snapshot = 'repo-root'",
        [],
    )
    .unwrap();

    // A changed directory is resolved again; no answer leaves the folder name
    // unmarked.
    write_session(other);
    assert_eq!(ingest(&[]), [other]);
    assert_eq!(project(), [state("other", 0)]);
    // An unmarked folder-name row is resolved again, not reused.
    assert_eq!(ingest(&[]), [other]);
    assert_eq!(project(), [state("other", 0)]);
    assert_eq!(ingest(&[(other, "other-root")]), [other]);
    assert_eq!(project(), [state("other-root", 1)]);
    // A row that lost its marker (a pre-migration row) is resolved again.
    conn.execute("update sessions set project_refined = 0", [])
        .unwrap();
    assert_eq!(ingest(&[(other, "other-root")]), [other]);
    assert_eq!(project(), [state("other-root", 1)]);
    // The marker only counts for a WSL row.
    conn.execute("update sessions set source_type = 'windows'", [])
        .unwrap();
    assert_eq!(ingest(&[]), [other]);
}

/// A generated session whose working directory is `directory`.
fn write_session_in(file: &Path, id: &str, directory: &str) {
    support::write_generated_session(file, id, 3);
    let text = std::fs::read_to_string(file)
        .unwrap()
        .replace(r"C:\\nonexistent\\generated", directory);
    std::fs::write(file, text).unwrap();
}

fn refined_scan_options(
    roots: Vec<codex_sessions_collector::codex::scanner::ScanRoot>,
) -> codex_sessions_collector::codex::scanner::ScanOptions {
    use codex_sessions_collector::path_mapping::PathMapper;
    codex_sessions_collector::codex::scanner::ScanOptions {
        roots,
        mapper: PathMapper::new(String::new()),
        parser: ParserOptions::default(),
        parser_workers: 1,
        wsl_root_retry_delays: vec![],
        thread_names: std::collections::HashMap::new(),
        force: true,
    }
}

/// T-172: a scan that rewrites a WSL session but is cancelled before its
/// project hints must not leave the previous `project_refined = 1` behind.
#[test]
fn a_cancelled_scan_leaves_a_reparsed_wsl_session_unmarked() {
    use codex_sessions_collector::codex::scanner::{ScanRoot, session_scan_roots};
    use codex_sessions_collector::codex::{self, CollectionBatching, parser::SourceType};
    use codex_sessions_collector::store::{OwnerMode, Store};
    let temp = TempDir::new("cancelled-refined");
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("wsl-session.jsonl");
    let directory = "/home/dev/t172-no-such-dir/repo-root/app";
    write_session_in(&file, "cancelled-refined", directory);
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let root = ScanRoot {
        path: file.to_string_lossy().into_owned(),
        availability_root_path: None,
        source_type: SourceType::Wsl,
        source_state: "active",
    };
    let options = refined_scan_options(session_scan_roots(home.to_str().unwrap(), SourceType::Wsl));
    codex::collect_file_with(&store, &options, &root, |paths| {
        paths
            .iter()
            .map(|path| (path.clone(), "repo-root".to_owned()))
            .collect()
    })
    .unwrap();
    let conn = open(&db);
    let project = || {
        support::rows(
            &conn,
            "select d.name as detected, s.project_refined as refined, s.source_type
             from sessions s left join projects d on d.id = s.detected_project_id",
        )
    };
    assert_eq!(
        project(),
        [json!({"detected": "repo-root", "refined": 1, "source_type": "wsl"})]
    );

    // The scan writes the batch (first lease) and is refused the project-hints
    // lease (second lease).
    let mut leases = 0;
    let report = codex::collect_coordinated(
        &store,
        &options,
        false,
        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        |_, _| {},
        |acquire| {
            if acquire {
                leases += 1;
                Ok(leases < 2)
            } else {
                Ok(true)
            }
        },
        CollectionBatching::default(),
    )
    .unwrap();
    assert_eq!(report.counts.files_parsed, 1);
    assert!(leases >= 2);
    assert_eq!(
        project(),
        [json!({"detected": "app", "refined": 0, "source_type": "wsl"})]
    );
}

/// T-172: only a resolved WSL name is marked. Backfill sets the marker with a
/// hint and clears it without one; a Windows session never carries it.
#[test]
fn backfill_and_windows_hints_mark_only_resolved_wsl_names() {
    use codex_sessions_collector::codex::scanner::ScanRoot;
    use codex_sessions_collector::codex::{self, parser::SourceType};
    use codex_sessions_collector::contract::{ProjectHint, SessionRef};
    use codex_sessions_collector::store::{OwnerMode, Store, writer};
    let temp = TempDir::new("backfill-refined");
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("wsl-session.jsonl");
    let directory = "/home/dev/t172-no-such-dir/repo-root/app";
    write_session_in(&file, "backfill-refined", directory);
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let options = refined_scan_options(vec![]);
    let root = ScanRoot {
        path: file.to_string_lossy().into_owned(),
        availability_root_path: None,
        source_type: SourceType::Wsl,
        source_state: "active",
    };
    codex::collect_file_with(&store, &options, &root, |_| Default::default()).unwrap();
    let conn = open(&db);
    let project = || {
        support::rows(
            &conn,
            "select d.name as detected, s.project_refined as refined
             from sessions s left join projects d on d.id = s.detected_project_id",
        )
    };
    let hint = [ProjectHint {
        working_directory: directory.to_owned(),
        project_name: "repo-root".to_owned(),
    }];
    let session = [SessionRef {
        session_id: Some("backfill-refined".to_owned()),
        source_path: root.path.clone(),
    }];
    let clear = || {
        conn.execute("update sessions set detected_project_id = null", [])
            .unwrap();
    };
    assert_eq!(project(), [json!({"detected": "app", "refined": 0})]);

    // Backfill with a resolver hint marks the row; without one it clears it.
    clear();
    writer::apply_project_backfill(&store.conn, &hint).unwrap();
    assert_eq!(project(), [json!({"detected": "repo-root", "refined": 1})]);
    clear();
    writer::apply_project_backfill(&store.conn, &[]).unwrap();
    assert_eq!(project(), [json!({"detected": "app", "refined": 0})]);

    // A Windows session takes the hinted name but is never marked.
    conn.execute("update sessions set source_type = 'windows'", [])
        .unwrap();
    writer::apply_project_hints(&store.conn, "codex", &session, &hint).unwrap();
    assert_eq!(project(), [json!({"detected": "repo-root", "refined": 0})]);
    clear();
    writer::apply_project_backfill(&store.conn, &hint).unwrap();
    assert_eq!(project(), [json!({"detected": "repo-root", "refined": 0})]);
}

#[test]
fn wsl_git_root_hints_never_replace_a_manual_project() {
    use codex_sessions_collector::contract::{ProjectHint, SessionRef};
    use codex_sessions_collector::store::{OwnerMode, Store, writer};
    let temp = TempDir::new("override-hints");
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    let db = viewer_database(&temp);
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    let directory = "/mnt/f/projects/repo-root/src";
    conn.execute(
        "update sessions set source_type = 'wsl', working_directory_display = ?",
        [directory],
    )
    .unwrap();
    conn.execute_batch(
        "insert into projects (name, description, is_active, created_at_utc, updated_at_utc)
           values ('Manual', '', 1, '2026-09-27T00:00:00.000Z', '2026-09-27T00:00:00.000Z');
         update sessions set project_override = 1,
           project_id = (select id from projects where name = 'Manual'),
           project_name_snapshot = 'Manual';",
    )
    .unwrap();
    let (session_id, source_path): (Option<String>, String) = conn
        .query_row(
            "select session_id, source_file_path from sessions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let sessions = [SessionRef {
        session_id,
        source_path,
    }];
    let hints = [ProjectHint {
        working_directory: directory.to_owned(),
        project_name: "repo-root".to_owned(),
    }];
    let project = |conn: &Connection| {
        support::rows(
            conn,
            "select s.project_override, s.project_name_snapshot, p.name as project,
                    s.project_refined
             from sessions s left join projects p on p.id = s.project_id",
        )
    };
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    writer::apply_project_hints(&store.conn, "codex", &sessions, &hints).unwrap();
    assert_eq!(
        project(&conn),
        [
            json!({"project_override": 1, "project_name_snapshot": "Manual", "project": "Manual", "project_refined": 1})
        ]
    );
    // Control: without the override the same hint does rename the session.
    conn.execute("update sessions set project_override = 0", [])
        .unwrap();
    writer::apply_project_hints(&store.conn, "codex", &sessions, &hints).unwrap();
    assert_eq!(
        project(&conn),
        [
            json!({"project_override": 0, "project_name_snapshot": "repo-root", "project": "repo-root", "project_refined": 1})
        ]
    );
}

#[test]
fn a_reparse_of_the_same_file_replaces_the_row_even_if_it_now_ends_earlier() {
    // A newer parser can drop trailing records (for example bookkeeping
    // events), so the reparse of the very same file ends earlier than the
    // stored row. It must still replace the row; the evidence ranking only
    // decides between different copies of a session.
    let temp = TempDir::new("reparse-same-file");
    let db = viewer_database(&temp);
    let home = support::codex_home(&temp, &["rich_session.jsonl"]);
    assert!(support::scan(&db, &home, &[]).status.success());
    let fresh = support::content_snapshot(&db);
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "update sessions set parser_version = 1,
           last_message_at_utc = '2099-01-01T00:00:00.000Z'
         where harness = 'codex'",
    )
    .unwrap();
    drop(conn);
    let output = support::scan(&db, &home, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    codex_sessions_collector::store::connection::ensure().unwrap();
    let conn = Connection::open(&db).unwrap();
    let (version, last): (i64, String) = conn
        .query_row(
            "select parser_version, last_message_at_utc from sessions where harness = 'codex' and session_id = 'parity-rich-001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        version,
        codex_sessions_collector::codex::parser::PARSER_VERSION
    );
    assert_ne!(last, "2099-01-01T00:00:00.000Z");
    // Rewritten messages get new row IDs; links must still point at the
    // same message positions.
    let linked = |conn: &Connection| -> Vec<(i64, Option<i64>)> {
        conn.prepare(
            "select t.tool_index, m.message_index from tool_calls t
             left join messages m on m.id = t.message_id and m.session_id = t.session_id
             order by t.session_id, t.tool_index",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let rescanned = linked(&conn);
    let without_links = |mut value: Value| {
        if let Some(calls) = value.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in calls {
                call.as_object_mut().unwrap().remove("message_id");
            }
        }
        value
    };
    support::assert_same(
        &without_links(fresh),
        &without_links(support::content_snapshot(&db)),
    );
    let reference = TempDir::new("reparse-same-file-reference");
    let reference_db = viewer_database(&reference);
    let reference_home = support::codex_home(&reference, &["rich_session.jsonl"]);
    assert!(
        support::scan(&reference_db, &reference_home, &[])
            .status
            .success()
    );
    codex_sessions_collector::store::connection::ensure().unwrap();
    assert_eq!(rescanned, linked(&Connection::open(&reference_db).unwrap()));
    assert!(rescanned.iter().any(|(_, index)| index.is_some()));
}
#[test]
fn prepared_and_fallback_ingests_queue_one_reference_to_a_lossless_v2_snapshot() {
    use codex_sessions_collector::{
        codex::parser::{self, AuthorType, Usage},
        contract::{self, Envelope, Record, SessionSnapshot},
        dart::DartDateTime,
        hub_client::SESSION_REF,
        hub_snapshot::{self, Children},
        path_mapping::PathMapper,
        store::{OwnerMode, Store, writer::SessionPreparationScope},
    };
    // Independent contract normalization N1-N7. This non-lineage fixture needs no N8.
    fn normalize(mut s: SessionSnapshot) -> SessionSnapshot {
        fn usage(u: &mut contract::UsageRecord, event: bool) {
            u.total_tokens = Usage::from(*u).total_tokens();
            if event {
                u.input_tokens = Some(u.input_tokens.unwrap_or(0));
                u.cached_input_tokens = Some(u.cached_input_tokens.unwrap_or(0));
                u.cache_write_input_tokens = Some(u.cache_write_input_tokens.unwrap_or(0));
                u.output_tokens = Some(u.output_tokens.unwrap_or(0));
                u.reasoning_output_tokens = Some(u.reasoning_output_tokens.unwrap_or(0));
                u.total_tokens = Some(u.total_tokens.unwrap_or(0));
            }
        }
        fn time(t: &mut Option<String>) {
            *t = t
                .as_deref()
                .and_then(DartDateTime::try_parse)
                .map(DartDateTime::to_iso8601);
        }
        usage(&mut s.session.usage, false);
        s.session.title = s
            .session
            .title
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.to_lowercase().starts_with("# agents.md"));
        s.session.summary = s
            .session
            .summary
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.to_lowercase() != "auto");
        s.session.thread_name = s
            .session
            .thread_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        time(&mut s.session.started_at_utc);
        time(&mut s.session.last_message_at_utc);
        for m in &mut s.messages {
            usage(&mut m.usage, false);
            time(&mut m.created_at_utc);
            m.author_type = AuthorType::from_name(&m.author_type).name().to_owned();
        }
        for t in &mut s.tool_calls {
            t.message_index = t.message_index.and_then(|i| {
                s.messages
                    .iter()
                    .filter(|m| m.index < i)
                    .map(|m| m.index)
                    .max()
            });
            time(&mut t.started_at_utc);
            time(&mut t.finished_at_utc);
        }
        for e in &mut s.usage_events {
            usage(&mut e.usage, true);
            time(&mut e.occurred_at_utc);
        }
        if s.extra == Some(serde_json::Value::Null) {
            s.extra = None;
        }
        s
    }
    let temp = support::TempDir::new("prepared_ref");
    let parsed = parser::parse_file(
        "../samples/collector-parity/sessions/rich_session.jsonl",
        Default::default(),
    )
    .unwrap();
    let path = "C:/synthetic/envelope.jsonl";
    let mapped = PathMapper::new("").map_windows_path(path);
    let snapshot = contract::codex_snapshot(
        &parsed.session,
        &contract::CodexSource {
            path,
            mapped: &mapped,
            state: "active",
            status: "available",
            size: parsed.snapshot_size,
            modified_utc: parsed.snapshot_modified_utc,
        },
        None,
        Vec::new(),
    );
    assert!(snapshot.session.usage.reasoning_output_tokens.is_some());
    let id = codex_sessions_collector::store::writer::session_row_id(
        "codex",
        snapshot.session.session_id.as_deref(),
        path,
    );
    let key = format!("session:{id}");
    for version in [1, 2] {
        let store = Store::open(
            &temp.path().join(format!("{version}.sqlite")),
            OwnerMode::Standalone,
        )
        .unwrap();
        store.conn.execute("insert into collector_hub_state(id,enabled,hub_url,machine_id) values(1,1,'http://127.0.0.1:1','fixture')", []).unwrap();
        let envelope = Envelope {
            contract: contract::CONTRACT_NAME.to_owned(),
            version,
            record: Record::SessionSnapshot(Box::new(snapshot.clone())),
        };
        let assert_reference = || {
            let rows: Vec<(i64, String, String)> = store
                .conn
                .prepare(
                    "select id,record_key,record_json from collector_upload_outbox order by id",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, key);
            assert_eq!(rows[0].2, SESSION_REF);
            let rebuilt = hub_snapshot::build(&store.conn, &id, Children::Include)
                .unwrap()
                .unwrap();
            let sent = Envelope::new(Record::SessionSnapshot(Box::new(rebuilt.clone())));
            assert_eq!(sent.version, 2);
            support::assert_same(
                &serde_json::to_value(normalize(snapshot.clone())).unwrap(),
                &serde_json::to_value(normalize(rebuilt)).unwrap(),
            );
            rows[0].0
        };
        store.apply(vec![envelope.clone()]).unwrap();
        let first = assert_reference();
        let _scope = SessionPreparationScope::enter(Some(0), |_| {});
        store.apply(vec![envelope]).unwrap();
        assert_eq!(
            assert_reference(),
            first,
            "unchanged fallback ingest must not replace the reference"
        );
    }
}

#[test]
fn launch_provenance_claude_distinguishes_cli_sdk_and_missing() {
    let temp = TempDir::new("claude-launch-provenance");
    let projects = temp.path().join("projects");
    std::fs::create_dir(&projects).unwrap();
    let project = projects.join("synthetic-project");
    std::fs::create_dir(&project).unwrap();
    let transcript = project.join("claude-launch.jsonl");
    let db = viewer_database(&temp);

    for entrypoint in [None, Some("cli"), Some("sdk-ts"), Some("t3-code")] {
        let mut record = json!({
            "type": "user", "sessionId": "launch-fixture",
            "timestamp": "2026-09-24T10:00:00Z",
            "message": {"role": "user", "content": "Synthetic input"}
        });
        if let Some(entrypoint) = entrypoint {
            record["entrypoint"] = json!(entrypoint);
        }
        std::fs::write(&transcript, format!("{record}\n")).unwrap();
        let output = collector()
            .args(["claude", "scan", "--force", "--no-wsl-projects", "--db"])
            .arg(&db)
            .arg("--claude-root")
            .arg(&projects)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        let conn = open(&db);
        let marker: Option<String> = conn
            .query_row(
                "select launch_marker from sessions where harness='claude' and session_id='launch-fixture'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker.as_deref(), entrypoint);
        assert_eq!(
            provenance_rows(&conn)[0].2.as_deref(),
            Some(match entrypoint {
                Some("cli") => "typed",
                Some("sdk-ts" | "t3-code") => "automated",
                _ => "unknown",
            })
        );
    }
}

#[test]
fn launch_provenance_codex_distinguishes_tui_exec_and_missing_turns() {
    let temp = TempDir::new("codex-launch-provenance");
    let home = support::codex_home(&temp, &[]);
    let transcript = support::day_folder(&home).join("rollout-launch.jsonl");
    let db = viewer_database(&temp);

    for (originator, source, trigger) in [
        ("codex_cli_rs", "cli", "user"),
        ("codex_exec", "exec", "exec"),
        ("T3 Code", "vscode", "user"),
    ] {
        let lines = [
            json!({"type":"session_meta","timestamp":"2026-09-24T10:00:00Z",
                   "payload":{"id":"launch-fixture","originator":originator,"source":source}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"one",
                   "turn_attribution":{"turn_id":"one","turn_trigger":trigger}}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Synthetic input"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user",
                   "content":[{"type":"input_text","text":"Synthetic input"}]}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"one"}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"two"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Synthetic input"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"two"}}),
            json!({"type":"event_msg","payload":{"type":"turn_started","turn_id":"three",
                   "turn_attribution":{"turn_id":"three","turn_trigger":"queue"}}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user",
                   "content":[{"type":"input_text","text":"Synthetic input"}]}}),
            json!({"type":"event_msg","payload":{"type":"turn_aborted","turn_id":"three"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Outside a turn"}}),
        ];
        let content: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&transcript, content).unwrap();
        let output = support::scan(&db, &home, &["--force"]);
        assert!(output.status.success(), "{:?}", output);
        let conn = open(&db);
        let session: (String, String) = conn
            .query_row(
                "select launch_marker, launch_originator from sessions where harness='codex' and session_id='launch-fixture'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(session, (source.to_owned(), originator.to_owned()));
        assert_eq!(
            provenance_rows(&conn)[0].2.as_deref(),
            Some(if source == "cli" {
                "unknown"
            } else {
                "automated"
            })
        );
        let mut query = conn
            .prepare(
                "select m.turn_trigger from messages m join sessions s on m.session_id=s.id
             where s.session_id='launch-fixture' and m.author_type='user' order by m.message_index",
            )
            .unwrap();
        let triggers = query
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            triggers,
            [
                Some(trigger.to_owned()),
                None,
                Some("queue".to_owned()),
                None
            ]
        );
        let session_id: String = conn
            .query_row(
                "select id from sessions where harness='codex' and session_id='launch-fixture'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let rebuilt = codex_sessions_collector::hub_snapshot::build(
            &conn,
            &session_id,
            codex_sessions_collector::hub_snapshot::Children::Include,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rebuilt.session.launch_marker.as_deref(), Some(source));
        assert_eq!(
            rebuilt.session.launch_originator.as_deref(),
            Some(originator)
        );
        assert_eq!(
            rebuilt
                .messages
                .iter()
                .map(|message| message.turn_trigger.clone())
                .collect::<Vec<_>>(),
            triggers
        );
    }
}

type SubmissionEvidenceRow = (Option<String>, Option<String>, Option<String>);

fn provenance_rows(conn: &Connection) -> Vec<SubmissionEvidenceRow> {
    conn.prepare(
        "select m.submission_evidence, m.turn_trigger, o.submission_origin
         from messages m join message_submission_origins o on o.message_id=m.id
         where m.author_type='user' order by m.message_index",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn synthetic_rollout(file: &Path, append: bool, records: &[Value]) {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(file)
        .unwrap();
    for record in records {
        writeln!(f, "{record}").unwrap();
    }
}

fn terminal_meta() -> Value {
    json!({"type":"session_meta","payload":{"id":"submission-proof","originator":"codex-tui","source":"cli"}})
}

fn turn_start(id: &str, trigger: Option<&str>) -> Value {
    json!({"type":"event_msg","payload":{"type":"turn_started","turn_id":id,
        "turn_attribution":{"turn_id":id,"turn_trigger":trigger}}})
}

fn codex_input(text: &str, kind: &str) -> Value {
    json!({"type":"response_item","payload":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":text}],
        "internal_chat_message_metadata_passthrough":{"content_item_kinds":[kind]}}})
}

#[test]
fn submission_provenance_claude_uses_each_record_in_a_single_session() {
    let temp = TempDir::new("mixed-entrypoint");
    let projects = temp.path().join("projects");
    let project = projects.join("synthetic");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join("proof.jsonl");
    let db = viewer_database(&temp);
    let rows = [Some("cli"), Some("sdk-ts"), None].map(|marker| {
        let mut row = json!({"type":"user","sessionId":"mixed","message":{"role":"user","content":"Identical input"}});
        if let Some(marker) = marker { row["entrypoint"] = json!(marker); }
        row
    });
    synthetic_rollout(&transcript, false, &rows);
    let result = collector()
        .args(["claude", "scan", "--force", "--no-wsl-projects", "--db"])
        .arg(&db)
        .arg("--claude-root")
        .arg(&projects)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        provenance_rows(&open(&db)),
        [
            (Some("cli".into()), None, Some("typed".into())),
            (Some("sdk-ts".into()), None, Some("automated".into())),
            (None, None, Some("unknown".into())),
        ]
    );
}

#[test]
fn submission_provenance_marks_steered_heartbeat_across_checkpoint() {
    let temp = TempDir::new("steered-heartbeat");
    let db = viewer_database(&temp);
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("rollout-heartbeat.jsonl");
    synthetic_rollout(
        &file,
        false,
        &[
            terminal_meta(),
            turn_start("a", Some("user")),
            json!({"type":"event_msg","payload":{"type":"exec_command_end","padding":"x".repeat(1_100_000)}}),
            codex_input("Synthetic prompt", "user.text"),
        ],
    );
    assert!(support::scan(&db, &home, &[]).status.success());
    synthetic_rollout(
        &file,
        true,
        &[
            codex_input("Scheduled heartbeat", "user.heartbeat"),
            codex_input("Unclassified steering", "user.text"),
        ],
    );
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from session_parse_checkpoints where steps_since_full=1"
        ),
        1
    );
    assert_eq!(
        provenance_rows(&conn),
        [
            (
                Some("user.text".into()),
                Some("user".into()),
                Some("unknown".into())
            ),
            (
                Some("user.heartbeat".into()),
                Some("user".into()),
                Some("automated".into())
            ),
            (
                Some("user.text".into()),
                Some("user".into()),
                Some("unknown".into())
            ),
        ]
    );
}

#[test]
fn submission_provenance_keeps_same_text_in_separate_turns() {
    for trigger in [Some("user"), None] {
        let temp = TempDir::new("equal-turn-prompts");
        let db = viewer_database(&temp);
        let home = support::codex_home(&temp, &[]);
        let file = support::day_folder(&home).join("rollout-repeat.jsonl");
        let echo =
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Same input"}});
        synthetic_rollout(
            &file,
            false,
            &[
                terminal_meta(),
                turn_start("one", trigger),
                json!({"type":"event_msg","payload":{"type":"exec_command_end","padding":"x".repeat(1_100_000)}}),
                echo.clone(),
                codex_input("Same input", "user.text"),
                json!({"type":"event_msg","payload":{"type":"turn_complete","turn_id":"one"}}),
            ],
        );
        assert!(support::scan(&db, &home, &[]).status.success());
        synthetic_rollout(
            &file,
            true,
            &[
                turn_start("two", trigger),
                echo.clone(),
                codex_input("Same input", "user.text"),
            ],
        );
        assert!(support::scan(&db, &home, &[]).status.success());
        let conn = open(&db);
        assert_eq!(
            count(
                &conn,
                "select count(*) from session_parse_checkpoints where steps_since_full=1"
            ),
            1
        );
        assert_eq!(
            count(
                &conn,
                "select count(*) from messages where author_type='user'"
            ),
            2,
            "{trigger:?}"
        );
        assert_eq!(
            count(
                &conn,
                "select count(*) from messages where raw_type='user_message'"
            ),
            0
        );
        assert!(support::scan(&db, &home, &["--force"]).status.success());
        assert_eq!(
            count(
                &conn,
                "select count(*) from messages where author_type='user'"
            ),
            2
        );
    }
}

#[test]
fn submission_provenance_legacy_context_does_not_duplicate_a_user_echo() {
    let temp = TempDir::new("legacy-echo");
    let home = support::codex_home(&temp, &[]);
    let db = viewer_database(&temp);
    synthetic_rollout(
        &support::day_folder(&home).join("rollout-legacy.jsonl"),
        false,
        &[
            json!({"type":"session_meta","payload":{"id":"legacy","source":{"internal":"tool"}}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Same input"}}),
            json!({"type":"turn_context","payload":{"model":"model-a"}}),
            codex_input("Same input", "user.text"),
        ],
    );
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where launch_marker='internal'"
        ),
        1
    );
    assert_eq!(
        provenance_rows(&conn),
        [(Some("user.text".into()), None, Some("unknown".into()))]
    );
}

#[test]
fn submission_provenance_uses_base_snapshot_replacement_for_schema34_replay() {
    use codex_sessions_collector::hub_snapshot::{self, Children};
    let temp = TempDir::new("old-wire-local");
    let db = viewer_database(&temp);
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("rollout-replay.jsonl");
    synthetic_rollout(
        &file,
        false,
        &[
            terminal_meta(),
            turn_start("a", Some("user")),
            codex_input("Synthetic prompt", "user.text"),
        ],
    );
    assert!(support::scan(&db, &home, &["--force"]).status.success());
    let conn = open(&db);
    let mut wire = serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(
        hub_snapshot::build(&conn, "session:submission-proof", Children::Include)
            .unwrap()
            .unwrap(),
    ))))
    .unwrap();
    support::strip_submission_provenance(&mut wire);
    let replay = temp.path().join("schema34-wire.jsonl");
    std::fs::write(&replay, format!("{wire}\n")).unwrap();
    let result = collector()
        .args(["apply", "--db"])
        .arg(&db)
        .arg("--input")
        .arg(&replay)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where launch_marker is null"
        ),
        1
    );
    assert_eq!(
        provenance_rows(&conn),
        [(None, None, Some("unknown".into()))]
    );
    assert!(support::scan(&db, &home, &["--force"]).status.success());
    assert_eq!(
        count(
            &conn,
            "select count(*) from sessions where launch_marker='cli' and launch_originator='codex-tui'"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from messages where provenance_producer='local_parser'"
        ),
        1
    );
    assert_eq!(
        provenance_rows(&conn),
        [(
            Some("user.text".into()),
            Some("user".into()),
            Some("unknown".into())
        )]
    );
}

#[test]
fn submission_provenance_claude_allowlists_prompt_shapes() {
    use codex_sessions_collector::claude;
    use codex_sessions_collector::claude::parser::{
        ClaudeOptions, ClaudeTranscript, parse_transcript,
    };
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};

    let temp = TempDir::new("claude-submission-shapes");
    let file = temp.path().join("shapes.jsonl");
    let mut records = Vec::new();
    let mut expected = Vec::new();
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let mapper = PathMapper::new("");
    let apply = |path: &Path, parsed: ClaudeTranscript| {
        let path = path.to_str().unwrap();
        let id = codex_sessions_collector::store::writer::session_row_id(
            "claude",
            parsed.session.session_id.as_deref(),
            path,
        );
        let report = claude::collect_file(
            &store,
            Path::new(path),
            SourceType::native(),
            &mapper,
            &ClaudeOptions::default(),
        )
        .unwrap();
        assert_eq!(report.counts.files_parsed, 1);
        id
    };
    let typed = |id: &str, at: &str| {
        store
            .conn
            .query_row(
                "select exists(select 1 from messages m
             join message_submission_origins o on m.id=o.message_id
             where m.session_id=? and m.created_at_utc=? and o.submission_origin='typed')",
                [id, at],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    };
    let original = json!({"type":"user","entrypoint":"sdk-ts","isCompactSummary":true,
        "isVisibleInTranscriptOnly":true,"message":{"role":"user","content":"Generated summary"}});
    records.push(original);
    for (kind, role, content, prompt) in [
        ("user", "user", json!("Prompt"), true),
        (
            "user",
            "user",
            json!([{"type":"text","text":"Prompt"}]),
            true,
        ),
        (
            "user",
            "user",
            json!([{"type":"text","text":"Prompt"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]),
            true,
        ),
        (
            "user",
            "user",
            json!([{"type":"text","text":"Tool callback"},{"type":"tool_result","content":"Result"}]),
            false,
        ),
        (
            "user",
            "user",
            json!([{"type":"text","text":"Generated"},{"type":"future"}]),
            false,
        ),
        (
            "user",
            "user",
            json!("<local-command-stdout>Output</local-command-stdout>"),
            false,
        ),
        (
            "user",
            "user",
            json!("<command-name>/clear</command-name>"),
            false,
        ),
        (
            "user",
            "user",
            json!("<system-reminder>Hook output</system-reminder>"),
            false,
        ),
        (
            "user",
            "user",
            json!("<task-notification>Finished</task-notification>"),
            false,
        ),
        (
            "user",
            "user",
            json!("[Request interrupted by user for tool use]"),
            false,
        ),
        ("user", "assistant", json!("Wrong role"), false),
        (
            "assistant",
            "assistant",
            json!([{"type":"text","text":"Response"}]),
            false,
        ),
    ] {
        for entrypoint in [Some("cli"), Some("sdk-ts"), Some("t3-code"), None] {
            for (field, value, generated) in [
                ("isMeta", json!(false), false),
                ("isMeta", json!(true), true),
                ("isCompactSummary", json!(true), true),
                ("isVisibleInTranscriptOnly", json!(true), true),
                ("isSidechain", json!(true), true),
                ("queueTranscriptOnly", json!(true), true),
                ("sourceToolAssistantUUID", json!("synthetic"), true),
                ("toolUseResult", json!(true), true),
                ("origin", json!({"kind":"human"}), false),
                ("origin", json!({"kind":"task-notification"}), true),
                ("turnOrigin", json!("task-notification"), true),
                ("textNotTyped", json!(false), false),
                ("textNotTyped", json!(true), true),
                ("textNotTyped", json!(null), true),
                ("handedOff", json!(false), false),
                ("handedOff", json!(true), true),
                ("promptSource", json!("typed"), false),
                ("promptSource", json!("sdk"), true),
                ("promptSource", json!("system"), true),
                ("promptSource", json!(null), true),
                ("wakeupSource", json!("schedule_wakeup"), true),
                ("wakeupSource", json!(null), true),
                ("isVirtual", json!(true), true),
                ("queueSkipAttachments", json!(true), true),
                ("scheduledTaskId", json!("synthetic"), true),
            ] {
                let tag = format!("shape-{}", records.len());
                let mut record = json!({"type":kind, "sessionId":"shapes",
                    "timestamp":"2026-09-24T10:00:00Z",
                    "message":{"role":role,"content":content}});
                if let Some(entrypoint) = entrypoint {
                    record["entrypoint"] = json!(entrypoint);
                }
                record[field] = value;
                let index = records.len();
                let at = format!("2026-09-24T10:00:{:02}.{:03}Z", index / 1000, index % 1000);
                record["timestamp"] = json!(at);
                expected.push((tag, at, prompt && !generated && entrypoint == Some("cli")));
                records.push(record);
            }
        }
    }
    synthetic_rollout(&file, false, &records);
    let parsed = parse_transcript(file.to_str().unwrap(), &ClaudeOptions::default()).unwrap();
    assert_eq!(parsed.session.launch_marker.as_deref(), Some("cli"));
    let id = apply(&file, parsed);
    for (tag, at, expected_typed) in expected {
        assert_eq!(typed(&id, &at), expected_typed, "{tag}");
    }
    assert!(
        count(
            &store.conn,
            "select count(*) from messages
        where json_extract(claude_native_metadata, '$.textNotTyped')=1"
        ) > 0
    );
    let rebuilt = codex_sessions_collector::hub_snapshot::build(
        &store.conn,
        &id,
        codex_sessions_collector::hub_snapshot::Children::Include,
    )
    .unwrap()
    .unwrap();
    assert!(rebuilt.messages.iter().any(|row| {
        row.claude_native_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("textNotTyped"))
            == Some(&json!(true))
    }));

    // Keep agentId separate from the isSidechain rows above. Together
    // they establish agent identity for the entire transcript.
    let mut agent_prompt = records[1].clone();
    agent_prompt["agentId"] = json!("synthetic");
    synthetic_rollout(&file, false, &[agent_prompt]);
    let parsed = parse_transcript(file.to_str().unwrap(), &ClaudeOptions::default()).unwrap();
    assert_eq!(parsed.session.launch_marker, None);
    let id = apply(&file, parsed);
    assert!(!typed(&id, records[1]["timestamp"].as_str().unwrap()));

    for launch in [Some("sdk-ts"), Some("t3-code"), None] {
        let mut first = records[1].clone();
        match launch {
            Some(entrypoint) => first["entrypoint"] = json!(entrypoint),
            None => {
                first.as_object_mut().unwrap().remove("entrypoint");
            }
        }
        synthetic_rollout(&file, false, &[first, records[1].clone()]);
        let parsed = parse_transcript(file.to_str().unwrap(), &ClaudeOptions::default()).unwrap();
        assert_eq!(parsed.session.launch_marker.as_deref(), launch);
        let id = apply(&file, parsed);
        assert!(!typed(&id, records[1]["timestamp"].as_str().unwrap()));
    }

    let parent = temp.path().join("subagents");
    std::fs::create_dir(&parent).unwrap();
    let agent = parent.join("agent-isolated.jsonl");
    synthetic_rollout(&agent, false, &[records[1].clone()]);
    let parsed = parse_transcript(agent.to_str().unwrap(), &ClaudeOptions::default()).unwrap();
    assert_eq!(parsed.session.launch_marker, None);
    let id = apply(&agent, parsed);
    assert!(!typed(&id, records[1]["timestamp"].as_str().unwrap()));
}

#[test]
fn submission_provenance_codex_allowlists_no_untrusted_turns() {
    let temp = TempDir::new("codex-submission-shapes");
    let db = viewer_database(&temp);
    let home = support::codex_home(&temp, &[]);
    let file = support::day_folder(&home).join("rollout-turn-shapes.jsonl");
    let turns: Vec<_> = [Some("user"), Some("user"), None, Some("automation")]
        .into_iter()
        .flat_map(|trigger| {
            ["user.text", "user.heartbeat", "user.image"].map(|kind| (trigger, kind))
        })
        .enumerate()
        .map(|(n, (trigger, kind))| {
            let id = format!("turn-{n}");
            let mut input = codex_input(&format!("Input {n}"), kind);
            input["payload"]["internal_chat_message_metadata_passthrough"]["turn_id"] = json!(id);
            (
                [
                    turn_start(&id, trigger),
                    input,
                    json!({"type":"event_msg","payload":{
                "type":"turn_complete","turn_id":id}}),
                ],
                (
                    Some(kind.to_owned()),
                    trigger.map(str::to_owned),
                    Some(
                        if trigger == Some("automation") || kind == "user.heartbeat" {
                            "automated"
                        } else {
                            "unknown"
                        }
                        .to_owned(),
                    ),
                ),
            )
        })
        .collect();
    let mut records = vec![
        terminal_meta(),
        json!({"type":"event_msg","payload":{"type":"exec_command_end","padding":"x".repeat(1_100_000)}}),
    ];
    records.extend(turns[0].0.clone());
    synthetic_rollout(&file, false, &records);
    assert!(support::scan(&db, &home, &[]).status.success());
    // The appended turns share the old TUI header, as in app-server resume.
    let appended: Vec<_> = turns[1..]
        .iter()
        .flat_map(|(records, _)| records.clone())
        .collect();
    synthetic_rollout(&file, true, &appended);
    assert!(support::scan(&db, &home, &[]).status.success());
    let conn = open(&db);
    assert_eq!(
        count(
            &conn,
            "select count(*) from session_parse_checkpoints where steps_since_full=1"
        ),
        1
    );
    let expected: Vec<_> = turns.into_iter().map(|(_, row)| row).collect();
    assert_eq!(provenance_rows(&conn), expected);
    assert!(support::scan(&db, &home, &["--force"]).status.success());
    assert_eq!(provenance_rows(&conn), expected);
}

#[test]
fn submission_provenance_native_markers_override_cli_launch_inference() {
    use codex_sessions_collector::claude::parser::{ClaudeOptions, parse_transcript};

    let temp = TempDir::new("claude-native-markers");
    let file = temp.path().join("native.jsonl");
    let prompt = |entrypoint| {
        json!({"type":"user","entrypoint":entrypoint,
        "message":{"role":"user","content":"Synthetic prompt"}})
    };
    for (field, value) in [
        ("textNotTyped", json!(true)),
        ("handedOff", json!(true)),
        ("promptSource", json!("sdk")),
        ("promptSource", json!("system")),
        ("wakeupSource", json!("schedule_wakeup")),
    ] {
        let mut generated = prompt("cli");
        generated[field] = value;
        synthetic_rollout(&file, false, &[generated, prompt("sdk-ts")]);
        let parsed = parse_transcript(file.to_str().unwrap(), &ClaudeOptions::default()).unwrap();
        assert_eq!(
            parsed.session.launch_marker.as_deref(),
            Some("sdk-ts"),
            "{field}"
        );
    }
}

#[test]
fn submission_provenance_codex_wire_labels_cannot_type_a_row() {
    use codex_sessions_collector::store::{OwnerMode, Store};

    let temp = TempDir::new("codex-wire-origin");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    for (version, evidence) in [
        (1, None),
        (2, None),
        (2, Some("user.text")),
        (2, Some("user.heartbeat")),
        (2, Some(r#"["user.text","user.heartbeat"]"#)),
    ] {
        let snapshot = support::sample_snapshot("codex-wire");
        let mut wire =
            serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(snapshot))))
                .unwrap();
        wire["version"] = json!(version);
        let row = &mut wire["record"]["messages"][0];
        row["submission_origin"] = json!("typed");
        if let Some(evidence) = evidence {
            row["submission_evidence"] = json!(evidence);
            row["turn_trigger"] = json!("user");
            row["claude_prompt_shape"] = json!(true);
            row["claude_native_metadata"] = json!({});
        }
        let envelope = contract::parse_line(&wire.to_string()).unwrap();
        let reencoded = serde_json::to_value(&envelope).unwrap();
        assert!(
            reencoded["record"]["messages"][0]
                .get("submission_origin")
                .is_none()
        );
        store.apply(vec![envelope]).unwrap();
        let rows = provenance_rows(&store.conn);
        let expected = if evidence.is_some_and(|kind| kind.contains("user.heartbeat")) {
            "automated"
        } else {
            "unknown"
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2.as_deref(), Some(expected));
    }
}

#[test]
fn submission_provenance_all_wire_cases_are_ineligible_locally() {
    use codex_sessions_collector::store::{OwnerMode, Store};

    let temp = TempDir::new("wire-authority");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let cases = support::submission_wire_cases();
    store
        .apply(
            cases
                .iter()
                .map(|wire| contract::parse_line(&wire.to_string()).unwrap())
                .collect(),
        )
        .unwrap();
    assert_eq!(
        count(&store.conn, "select count(*) from messages"),
        cases.len() as i64
    );
    assert_eq!(
        count(
            &store.conn,
            "select count(*) from messages where provenance_producer is not null"
        ),
        0
    );
    assert_eq!(
        count(
            &store.conn,
            "select count(*) from message_submission_origins where submission_origin='typed'"
        ),
        0
    );
}

#[test]
fn submission_provenance_sidechain_applies_to_the_whole_transcript() {
    use codex_sessions_collector::claude::{collect_file, parser::ClaudeOptions};
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};

    let prompt = json!({"type":"user","sessionId":"mixed-sidechain","entrypoint":"cli",
        "message":{"role":"user","content":"Synthetic prompt"}});
    let agent = json!({"type":"assistant","sessionId":"mixed-sidechain","agentId":"worker",
        "isSidechain":true,"message":{"role":"assistant","content":"reply"}});
    for order in ["before", "after", "append"] {
        let temp = TempDir::new("sidechain");
        let path = temp.path().join("mixed.jsonl");
        let db = temp.path().join("store.sqlite");
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        codex_sessions_collector::hub_client::enable_for_collection(
            &db,
            OwnerMode::Standalone,
            "http://127.0.0.1:9",
        )
        .unwrap();
        let ingest = |path: &Path| {
            collect_file(
                &store,
                path,
                SourceType::native(),
                &PathMapper::new(""),
                &ClaudeOptions::default(),
            )
            .unwrap()
        };
        let typed = || {
            count(
                &store.conn,
                "select count(*) from message_submission_origins where submission_origin='typed'",
            )
        };
        match order {
            "before" => synthetic_rollout(&path, false, &[agent.clone(), prompt.clone()]),
            "after" => synthetic_rollout(&path, false, &[prompt.clone(), agent.clone()]),
            _ => {
                synthetic_rollout(
                    &path,
                    false,
                    &[
                        prompt.clone(),
                        json!({"type":"summary","padding":"x".repeat(1_100_000)}),
                    ],
                );
                let first = if cfg!(windows) {
                    path.with_file_name("MIXED.jsonl")
                } else {
                    path.clone()
                };
                ingest(&first);
                assert_eq!(typed(), 1);
                assert_eq!(store.conn.execute("delete from collector_upload_outbox where record_key='session:claude:session:mixed-sidechain'", []).unwrap(), 1);
                assert_eq!(
                    count(
                        &store.conn,
                        "select count(*) from session_parse_checkpoints"
                    ),
                    1
                );
                synthetic_rollout(&path, true, std::slice::from_ref(&agent));
            }
        }
        ingest(&path);
        assert_eq!(typed(), 0, "{order}");
        if order == "append" {
            assert_eq!(
                count(
                    &store.conn,
                    "select count(*) from collector_upload_outbox where record_key='session:claude:session:mixed-sidechain'"
                ),
                1
            );
        }
        assert_eq!(
            count(
                &store.conn,
                "select count(*) from sessions where thread_source='subagent' and launch_marker is null"
            ),
            1,
            "{order}"
        );
    }
}

#[cfg(windows)]
#[test]
fn submission_provenance_windows_subagent_directory_alias_never_types() {
    use codex_sessions_collector::claude::{collect_file, parser::ClaudeOptions};
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};

    let temp = TempDir::new("subagent-case");
    let lower = temp.path().join("subagents").join("agent-fixture.jsonl");
    let upper = temp.path().join("SUBAGENTS").join("agent-fixture.jsonl");
    std::fs::create_dir(lower.parent().unwrap()).unwrap();
    synthetic_rollout(
        &lower,
        false,
        &[json!({"type":"user","sessionId":"subagent-case",
        "entrypoint":"cli","message":{"role":"user","content":"Synthetic prompt"}})],
    );
    assert_eq!(lower.canonicalize().unwrap(), upper.canonicalize().unwrap());
    let dotted = temp.path().join("subagents.").join("agent-fixture.jsonl");
    let alias = temp.path().join("alias");
    let created = support::test_command("cmd")
        .creation_flags(0x08000000)
        .args(["/c", "mklink", "/J"])
        .arg(&alias)
        .arg(lower.parent().unwrap())
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let linked = alias.join("agent-fixture.jsonl");

    for (name, path, source_type, expected) in [
        ("win-lower", &lower, SourceType::Windows, 0),
        ("win-upper", &upper, SourceType::Windows, 0),
        ("win-dot", &dotted, SourceType::Windows, 0),
        ("win-junction", &linked, SourceType::Windows, 0),
        ("wsl-lower", &lower, SourceType::Wsl, 0),
        ("wsl-upper", &upper, SourceType::Wsl, 1),
    ] {
        let db = temp.path().join(format!("{name}.sqlite"));
        let store = Store::open(&db, OwnerMode::Standalone).unwrap();
        let report = collect_file(
            &store,
            path,
            source_type,
            &PathMapper::new(""),
            &ClaudeOptions::default(),
        )
        .unwrap();
        assert_eq!(report.counts.files_parsed, 1, "{name}");
        assert_eq!(
            count(&store.conn, "select count(*) from messages"),
            1,
            "{name}"
        );
        assert_eq!(
            count(
                &store.conn,
                "select count(*) from message_submission_origins where submission_origin='typed'"
            ),
            expected,
            "{name}"
        );
    }
    std::fs::remove_dir(alias).unwrap();
}

#[test]
fn submission_provenance_local_parser_witness_is_not_transferred_by_replay() {
    use codex_sessions_collector::claude::{collect_file, parser::ClaudeOptions};
    use codex_sessions_collector::hub_snapshot::{self, Children};
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};

    let temp = TempDir::new("claude-local-source");
    let db = viewer_database(&temp);
    let store = Store::open(&db, OwnerMode::Viewer).unwrap();
    let projects = temp.path().join("projects");
    let project = projects.join("fixture");
    std::fs::create_dir_all(&project).unwrap();
    let file = project.join("local.jsonl");
    let native = json!({"type":"user","sessionId":"local-source","entrypoint":"cli",
        "message":{"role":"user","content":"Synthetic prompt"}});
    synthetic_rollout(&file, false, std::slice::from_ref(&native));
    let ingest = || {
        collect_file(
            &store,
            &file,
            SourceType::native(),
            &PathMapper::new(""),
            &ClaudeOptions::default(),
        )
        .unwrap()
    };
    let typed = || {
        count(
            &store.conn,
            "select count(*) from message_submission_origins where submission_origin='typed'",
        )
    };
    assert_eq!(ingest().counts.files_parsed, 1);
    assert_eq!(typed(), 1);
    let id = count(&store.conn, "select id from messages");

    let snapshot = hub_snapshot::build(
        &store.conn,
        "claude:session:local-source",
        Children::Include,
    )
    .unwrap()
    .unwrap();
    let mut wire =
        serde_json::to_value(Envelope::new(Record::SessionSnapshot(Box::new(snapshot)))).unwrap();
    assert!(
        wire["record"]["messages"][0]
            .get("provenance_producer")
            .is_none()
    );
    wire["record"]["messages"][0]["provenance_producer"] = json!("local_parser");
    store
        .apply(vec![contract::parse_line(&wire.to_string()).unwrap()])
        .unwrap();
    assert_eq!(count(&store.conn, "select id from messages"), id);
    assert_eq!(
        count(
            &store.conn,
            "select count(*) from messages where provenance_producer is not null"
        ),
        0
    );
    assert_eq!(typed(), 0);

    // Historical rows have neither launch metadata nor a producer stamp.
    support::strip_submission_provenance(&mut wire);
    store
        .apply(vec![contract::parse_line(&wire.to_string()).unwrap()])
        .unwrap();
    assert_eq!(
        count(
            &store.conn,
            "select count(*) from sessions where launch_marker is null"
        ),
        1
    );
    assert_eq!(typed(), 0);
    let output = collector()
        .args(["claude", "scan", "--force", "--no-wsl-projects", "--db"])
        .arg(&db)
        .arg("--claude-root")
        .arg(&projects)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(typed(), 1);

    // A new parse can establish a local witness again.
    synthetic_rollout(&file, true, &[native]);
    assert_eq!(ingest().counts.files_parsed, 1);
    assert_eq!(
        count(
            &store.conn,
            "select count(*) from messages where provenance_producer='local_parser'"
        ),
        2
    );
    assert_eq!(typed(), 2);
}

#[test]
fn submission_provenance_sql_negative_markers_override_a_local_shape() {
    use codex_sessions_collector::claude::{collect_file, parser::ClaudeOptions};
    use codex_sessions_collector::path_mapping::PathMapper;
    use codex_sessions_collector::store::{OwnerMode, Store};

    let temp = TempDir::new("claude-shape-override");
    let store = Store::open(&viewer_database(&temp), OwnerMode::Viewer).unwrap();
    let file = temp.path().join("local.jsonl");
    synthetic_rollout(
        &file,
        false,
        &[
            json!({"type":"user","sessionId":"local-shape","entrypoint":"cli",
        "message":{"role":"user","content":"Synthetic prompt"}}),
        ],
    );
    collect_file(
        &store,
        &file,
        SourceType::native(),
        &PathMapper::new(""),
        &ClaudeOptions::default(),
    )
    .unwrap();
    let typed = || {
        count(
            &store.conn,
            "select count(*) from message_submission_origins where submission_origin='typed'",
        )
    };
    assert_eq!(typed(), 1);
    for (field, value) in [
        ("isMeta", json!(true)),
        ("isCompactSummary", json!(true)),
        ("isVisibleInTranscriptOnly", json!(true)),
        ("isSidechain", json!(true)),
        ("queueTranscriptOnly", json!(true)),
        ("textNotTyped", json!(true)),
        ("handedOff", json!(true)),
        ("promptSource", json!("sdk")),
        ("wakeupSource", Value::Null),
        ("scheduledTaskId", json!("synthetic")),
        ("isVirtual", json!(true)),
        ("queueSkipAttachments", json!(true)),
        ("hasAgentId", json!(true)),
        ("hasToolAssistant", json!(true)),
        ("hasToolUseResult", json!(true)),
        ("hasToolResultBlock", json!(true)),
        ("hasGeneratedText", json!(true)),
        ("isSubagentFile", json!(true)),
        ("originKind", json!("task-notification")),
        ("turnOrigin", json!("task-notification")),
    ] {
        let metadata = Value::Object([(field.to_owned(), value)].into_iter().collect());
        // Keep the local stamp and shape true to isolate the SQL predicate.
        store
            .conn
            .execute(
                "update messages set claude_native_metadata=?",
                [metadata.to_string()],
            )
            .unwrap();
        assert_eq!(typed(), 0, "{field}");
    }
}
