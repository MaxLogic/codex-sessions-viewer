//! Rebuild the hub contract from authoritative stored rows.
//! Omit children for constant-size ingest deduplication; include them only at delivery.

use crate::contract::*;
use crate::dart::DartDateTime;
use crate::store::schema::{StoreError, StoreResult};
use rusqlite::{Connection, OptionalExtension, params};
#[derive(Clone, Copy)]
pub enum Children {
    Include,
    Omit,
}

struct Row {
    session_id: Option<String>,
    harness: String,
    source_type: String,
    source_file_path: String,
    source_file_unc_path: Option<String>,
    display_path: String,
    platform_path: String,
    file_size: Option<i64>,
    modified_utc: Option<String>,
    source_state: String,
}

/// Rebuild only from authoritative stored rows, never from a dead-letter payload.
/// Both local and hub writers retain the same content columns.
pub fn build(
    conn: &Connection,
    id: &str,
    children: Children,
) -> StoreResult<Option<SessionSnapshot>> {
    let found = conn
        .prepare_cached(
            "select session_id, harness, source_type, source_file_path, source_file_unc_path,
                    display_path, platform_path, file_size, modified_utc,
                    coalesce(source_state, 'missing'),
                    thread_name, thread_source, parent_thread_id, forked_from_id,
                    history_base_thread_id, history_base_end_ordinal,
                    history_base_end_byte_offset, subagent_history_start_ordinal,
                    coalesce(usage_projection_status, 'complete'), agent_nickname, agent_role,
                    subagent_depth, working_directory_display, working_directory_platform,
                    working_directory_unc, title, summary, started_at_utc, last_message_at_utc,
                    models_used, input_tokens, output_tokens, cached_input_tokens, total_tokens,
                    coalesce(parser_version, 0), detected_project_id,
                    cache_write_input_tokens, reasoning_output_tokens, project_hints_json, project_refined, scan_status,
                    launch_marker, launch_originator,
                    case when parse_options_hash is not null then message_count end as parsed_message_count
             from sessions
             where id = ?",
        )?
        .query_row([id], |row| {
            let source = Row {
                session_id: row.get(0)?,
                harness: row
                    .get::<_, Option<String>>(1)?
                    .unwrap_or_else(|| "codex".to_owned()),
                source_type: row
                    .get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "windows".to_owned()),
                source_file_path: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                source_file_unc_path: row.get(4)?,
                display_path: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                platform_path: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                file_size: row.get(7)?,
                modified_utc: row.get(8)?,
                source_state: row.get(9)?,
            };
            let session = SessionRecord {
                session_id: source.session_id.clone(),
                thread_name: row.get(10)?,
                thread_source: row.get(11)?,
                launch_marker: row.get(41)?,
                launch_originator: row.get(42)?,
                parent_thread_id: row.get(12)?,
                forked_from_id: row.get(13)?,
                history_base_thread_id: row.get(14)?,
                history_base_end_ordinal_exclusive: row.get(15)?,
                history_base_end_byte_offset: row.get(16)?,
                subagent_history_start_ordinal: row.get(17)?,
                usage_projection_status: row.get(18)?,
                agent_nickname: row.get(19)?,
                agent_role: row.get(20)?,
                subagent_depth: row.get(21)?,
                working_directory_display: row.get(22)?,
                working_directory_platform: row.get(23)?,
                working_directory_unc: row.get(24)?,
                title: row.get(25)?,
                summary: row.get(26)?,
                started_at_utc: row.get(27)?,
                last_message_at_utc: row.get(28)?,
                models: decode_membership(row.get::<_, Option<String>>(29)?.as_deref()),
                usage: UsageRecord {
                    input_tokens: row.get(30)?,
                    output_tokens: row.get(31)?,
                    cached_input_tokens: row.get(32)?,
                    total_tokens: row.get(33)?,
                    cache_write_input_tokens: row.get(36)?,
                    reasoning_output_tokens: row.get(37)?
                },
                parser_version: row.get(34)?,
                parsed_message_count: row.get("parsed_message_count")?,
            };
            Ok((source, session, row.get::<_, Option<i64>>(35)?, row.get::<_, Option<String>>(38)?, row.get::<_, bool>(39)?, row.get::<_, Option<String>>(40)?))
        })
        .optional()?;
    let Some((source, mut session, project_id, hints, refined, scan_status)) = found else {
        return Ok(None);
    };
    // Parsed session identities and status-only placeholder identities are
    // disjoint in the writer. Rebuild every parsed entity's stored history,
    // including after a later parse error, without relying on a clock or a
    // current parse-status eligibility rule. Placeholders only send status.
    if crate::store::writer::session_row_id(
        &source.harness,
        source.session_id.as_deref(),
        &source.source_file_path,
    ) != id
        || source.source_file_path.is_empty()
    {
        return Ok(None);
    }
    let include = matches!(children, Children::Include);
    let messages = if include {
        messages(conn, id)?
    } else {
        Vec::new()
    };
    session.title = session.title.filter(|s| !s.is_empty());
    session.summary = session.summary.filter(|s| !s.is_empty());
    let project_hints = if let Some(text) = hints {
        serde_json::from_str(&text).map_err(|e| StoreError::Io(std::io::Error::other(e)))?
    } else {
        match (
            &session.working_directory_display,
            project_id.filter(|_| refined),
        ) {
            (Some(directory), Some(project)) => conn
                .prepare_cached("select name from projects where id = ?")?
                .query_row([project], |row| row.get::<_, String>(0))
                .optional()?
                .map(|name| ProjectHint {
                    working_directory: directory.clone(),
                    project_name: name,
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    };
    let extra = conn
        .prepare_cached("select extra_json from session_source_extras where session_row_id = ?")?
        .query_row([id], |row| row.get::<_, String>(0))
        .optional()?
        .map(|text| {
            serde_json::from_str(&text).map_err(|e| StoreError::Io(std::io::Error::other(e)))
        })
        .transpose()?;
    let normalized_path_keys = conn
        .prepare_cached(
            "select path_key from session_path_keys where session_id = ? order by rowid",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let state = match source.source_state.as_str() {
        state @ ("active" | "codex_archived" | "missing") => state.to_owned(),
        _ => "missing".to_owned(),
    };
    let mapped = if source.source_type == "wsl" {
        crate::path_mapping::mnt_to_windows_path(&source.platform_path)
            .or_else(|| source.source_file_unc_path.clone())
            .unwrap_or_else(|| source.source_file_path.clone())
    } else {
        source.source_file_path.clone()
    };
    let snapshot = SessionSnapshot {
        harness: source.harness,
        machine_id: None,
        source: Source {
            path: source.source_file_path.clone(),
            environment: source.source_type,
            state,
            // The snapshot describes retained parsed history. The separate
            // status record below carries the current lifecycle (including missing).
            status: if scan_status.as_deref() == Some("changed_pending_parse") {
                "changed_pending_parse"
            } else {
                "available"
            }
            .to_owned(),
            size: source.file_size.unwrap_or(0).max(0) as u64,
            modified_utc: source
                .modified_utc
                .filter(|value| DartDateTime::try_parse(value).is_some())
                .or_else(|| session.last_message_at_utc.clone())
                .or_else(|| session.started_at_utc.clone())
                .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned()),
            display_path: source.display_path,
            mapped_source_file_path: mapped,
            unc_path: source.source_file_unc_path,
            platform_path: source.platform_path,
            normalized_path_keys,
        },
        tool_calls: if include {
            tool_calls(conn, id)?
        } else {
            Vec::new()
        },
        usage_events: if include {
            usage_events(conn, id)?
        } else {
            Vec::new()
        },
        session,
        messages,
        project_hints,
        extra,
    };
    Ok(Some(snapshot))
}

fn decode_membership(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split('|')
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn messages(conn: &Connection, id: &str) -> StoreResult<Vec<MessageRecord>> {
    let mut statement = conn.prepare_cached(
        "select message_index, author_type, raw_type, created_at_utc, first_line, content_plain,
                content_preview, content_truncated, token_input, token_output, token_cached,
                token_total, model, has_tool_calls, has_error, token_cache_write, token_reasoning,
                turn_trigger, submission_evidence, claude_prompt_shape, claude_native_metadata
         from messages where session_id = ? order by message_index",
    )?;
    let rows = statement.query_map([id], |row| {
        let message = MessageRecord {
            index: row.get(0)?,
            author_type: row.get(1)?,
            raw_type: row.get(2)?,
            turn_trigger: row.get(17)?,
            submission_evidence: row.get(18)?,
            claude_prompt_shape: row.get(19)?,
            claude_native_metadata: None,
            created_at_utc: row.get(3)?,
            first_line: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            content_plain: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            content_preview: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            content_truncated: row.get::<_, Option<bool>>(7)?.unwrap_or(false),
            usage: UsageRecord {
                input_tokens: row.get(8)?,
                output_tokens: row.get(9)?,
                cached_input_tokens: row.get(10)?,
                total_tokens: row.get(11)?,
                cache_write_input_tokens: row.get(15)?,
                reasoning_output_tokens: row.get(16)?,
            },
            model: row.get(12)?,
            has_tool_calls: row.get::<_, Option<bool>>(13)?.unwrap_or(false),
            has_error: row.get::<_, Option<bool>>(14)?.unwrap_or(false),
        };
        Ok((message, row.get::<_, Option<String>>(20)?))
    })?;
    rows.map(|row| {
        let (mut message, metadata) = row?;
        message.claude_native_metadata = metadata
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
        Ok(message)
    })
    .collect()
}

/// `message_index` is the linked message's index plus one: the writer links
/// a call to the last message before that index, which is the same message.
fn tool_calls(conn: &Connection, id: &str) -> StoreResult<Vec<ToolCallRecord>> {
    let mut statement = conn.prepare_cached(
        "select t.tool_index, m.message_index, t.tool_name, t.status, t.started_at_utc,
                t.finished_at_utc, t.input_preview, t.output_preview, t.output_truncated,
                t.error_message
         from tool_calls t left join messages m on m.id = t.message_id
         where t.session_id = ? order by t.tool_index, t.id",
    )?;
    let rows = statement.query_map([id], |row| {
        Ok(ToolCallRecord {
            tool_index: row.get(0)?,
            message_index: row.get::<_, Option<i64>>(1)?.map(|index| index + 1),
            tool_name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            status: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            started_at_utc: row.get(4)?,
            finished_at_utc: row.get(5)?,
            input_preview: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            output_preview: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            output_truncated: row.get::<_, Option<bool>>(8)?.unwrap_or(false),
            error_message: row.get(9)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn usage_events(conn: &Connection, id: &str) -> StoreResult<Vec<UsageEventRecord>> {
    let mut statement = conn.prepare_cached(
        "select e.source_record_ordinal, e.rollout_ordinal, e.turn_ordinal, e.epoch,
                e.occurred_at_utc, e.model, nullif(c.display_path_raw,''), nullif(c.unc_path_raw,''),
                e.input_tokens, e.cached_input_tokens, e.cache_write_input_tokens,
                e.output_tokens, e.reasoning_output_tokens, e.total_tokens,
                i.provider, i.request_input_tokens, i.model_context_window,
                i.billable_units_json, e.derivation, e.branch_scope, e.event_fingerprint
         from usage_events e
         left join usage_path_contexts c on c.id = e.path_context_id
         left join usage_event_inputs i
           on i.session_row_id = e.session_row_id
          and i.source_record_ordinal = e.source_record_ordinal
         where e.session_row_id = ? order by e.source_record_ordinal",
    )?;
    let rows = statement.query_map(params![id], |row| {
        Ok(UsageEventRecord {
            source_record_ordinal: row.get(0)?,
            rollout_ordinal: row.get(1)?,
            turn_ordinal: row.get(2)?,
            counter_epoch: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            occurred_at_utc: row.get(4)?,
            model: row.get(5)?,
            working_directory: row.get(6)?,
            working_directory_unc: row.get(7)?,
            usage: UsageRecord {
                input_tokens: row.get(8)?,
                cached_input_tokens: row.get(9)?,
                cache_write_input_tokens: row.get(10)?,
                output_tokens: row.get(11)?,
                reasoning_output_tokens: row.get(12)?,
                total_tokens: row.get(13)?,
            },
            provider: row.get(14)?,
            request_input_tokens: row.get(15)?,
            model_context_window: row.get(16)?,
            billable_units: row
                .get::<_, Option<String>>(17)?
                .map(|text| {
                    serde_json::from_str(&text).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            17,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })
                })
                .transpose()?,
            derivation: row.get(18)?,
            branch_scope: row.get(19)?,
            event_fingerprint: row.get(20)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Status-only rows can exist without a valid parsed snapshot.
pub(crate) fn current_status(conn: &Connection, id: &str) -> StoreResult<Option<SourceStatus>> {
    Ok(conn
        .query_row(
            "select coalesce(harness,'codex'), source_file_path, source_type, scan_status,
                coalesce(source_state,'active'), parse_error from sessions where id=?",
            [id],
            |row| {
                Ok(SourceStatus {
                    harness: row.get(0)?,
                    path: row.get(1)?,
                    environment: row.get(2)?,
                    status: row.get(3)?,
                    state: row.get(4)?,
                    message: row.get(5)?,
                })
            },
        )
        .optional()?)
}

/// Hash the small header plus the writer's complete child-row digest.
pub fn state_digest(conn: &Connection, id: &str) -> StoreResult<Option<String>> {
    let Some(header) = build(conn, id, Children::Omit)? else {
        return Ok(None);
    };
    let content: Option<String> =
        conn.query_row("select content_hash from sessions where id=?", [id], |r| {
            r.get(0)
        })?;
    let mut json =
        serde_json::to_string(&header).map_err(|e| StoreError::Io(std::io::Error::other(e)))?;
    json.push('\n');
    json.push_str(content.as_deref().unwrap_or(""));
    Ok(Some(crate::dart::sha256_hex(json.as_bytes())))
}
