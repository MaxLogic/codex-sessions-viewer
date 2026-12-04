//! Read-only queries over collected history (`query` commands).
//!
//! Output is the versioned JSON contract `codex-sessions-viewer.query`
//! version 2. Every command opens the database read-only with `query_only`,
//! reads through the `history_*` views (migration 019) inside one read
//! transaction, validates its limits, and pages with keyset cursors so a page
//! never repeats or skips rows of the same ordering. Nothing here writes,
//! starts the viewer, contacts a network service, or calls a model.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params_from_iter};
use serde_json::{Map, Value, json};

use crate::dart::DartDateTime;
use crate::settings::default_viewer_database;
use crate::store::schema::{last_applied_version, metadata};

pub const QUERY_CONTRACT: &str = "codex-sessions-viewer.query";
pub const QUERY_CONTRACT_VERSION: u32 = 2;
/// The first schema with the `history_*` views.
pub const VIEWS_SCHEMA_VERSION: i64 = 19;

/// Longest time one query statement may run, locally and on the hub.
pub const QUERY_TIME_LIMIT: Duration = Duration::from_secs(10);
/// A hub client waits for the hub's own query limit plus room for TLS, the
/// reverse proxy and the network, so a slow query reaches the caller as the
/// hub's timeout error rather than as a client-side timeout.
pub const HUB_QUERY_CLIENT_TIMEOUT: Duration = Duration::from_secs(QUERY_TIME_LIMIT.as_secs() + 20);
const MAX_QUERY_CHARS: usize = 2000;
const MAX_QUERY_WORDS: usize = 30;

const USAGE: &str = "\
codex-sessions-collector query: read-only access to collected session history.

USAGE:
  query status
  query projects  [--limit N] [--cursor C]
  query sessions  [FILTERS] [--limit N] [--cursor C]
  query search    --query TEXT [FILTERS] [--include-tools] [--limit N] [--chars N] [--cursor C]
  query session   --session REF
  query messages  --session REF [--after-index N] [--include-tools] [--limit N] [--chars N]
  query message   --session REF --index N [--text-offset N] [--chars N]
                  (or --ref history://MACHINE/HARNESS/SESSION#INDEX)
  query export    --session REF [--export-format json|markdown] [--include-tools]
                  [--after-index N] [--max-messages N] [--chars N] [--max-chars N]

FILTERS:
  --project NAME   exact project name, case-insensitive
  --path DIR       working directory DIR and its subfolders
  --since TIME     inclusive; a UTC date (2026-09-01) or a timestamp with an offset
  --until TIME     exclusive; same forms as --since
  --harness NAME   repeatable, e.g. codex, claude
  --machine ID     repeatable machine ID

COMMON:
  --db FILE        database (default: platform user data folder)
  --format json|text   json (default) or readable text
  --hub URL        optional personal hub (HTTPS or loopback)
  --hub-machine ID  machine on the hub; owner token from CODEX_SESSIONS_HUB_OWNER_TOKEN
";

#[derive(Debug)]
pub enum QueryError {
    Usage(String),
    Failed(String),
    Refused(String),
    NotFound(String),
    /// The statement ran past `QUERY_TIME_LIMIT`, or the hub did not answer.
    TimedOut(String),
}

impl QueryError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Refused(_) => 3,
            Self::Failed(_) | Self::NotFound(_) | Self::TimedOut(_) => 1,
        }
    }

    /// Stable error class in the error JSON and the hub's `/v1/query` reply.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Usage(_) => "usage",
            Self::Failed(_) => "failed",
            Self::Refused(_) => "refused",
            Self::NotFound(_) => "not_found",
            Self::TimedOut(_) => "timeout",
        }
    }

    fn from_code(code: &str, message: String) -> Option<Self> {
        Some(match code {
            "usage" => Self::Usage(message),
            "failed" => Self::Failed(message),
            "refused" => Self::Refused(message),
            "not_found" => Self::NotFound(message),
            "timeout" => Self::TimedOut(message),
            _ => return None,
        })
    }

    fn message(&self) -> &str {
        match self {
            Self::Usage(message)
            | Self::Failed(message)
            | Self::Refused(message)
            | Self::NotFound(message)
            | Self::TimedOut(message) => message,
        }
    }
}

impl From<rusqlite::Error> for QueryError {
    fn from(error: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(code, _) = &error
            && code.code == rusqlite::ErrorCode::OperationInterrupted
        {
            return Self::TimedOut(format!(
                "The query took longer than {} seconds and was stopped; narrow it with filters or a lower --limit.",
                QUERY_TIME_LIMIT.as_secs()
            ));
        }
        Self::Failed(format!("SQLite error: {error}"))
    }
}

impl From<crate::store::StoreError> for QueryError {
    fn from(error: crate::store::StoreError) -> Self {
        Self::Failed(error.to_string())
    }
}

type QueryResult<T> = Result<T, QueryError>;

#[derive(Default)]
struct Options {
    db: Option<PathBuf>,
    hub_url: Option<String>,
    hub_machine: Option<String>,
    text: bool,
    query: Option<String>,
    project: Option<String>,
    path: Option<String>,
    since: Option<String>,
    until: Option<String>,
    harnesses: Vec<String>,
    machines: Vec<String>,
    include_tools: bool,
    limit: Option<i64>,
    chars: Option<i64>,
    cursor: Option<String>,
    session: Option<String>,
    reference: Option<String>,
    after_index: Option<i64>,
    index: Option<i64>,
    text_offset: Option<i64>,
    export_format: Option<String>,
    max_messages: Option<i64>,
    max_chars: Option<i64>,
}

fn number(name: &str, value: &str) -> QueryResult<i64> {
    value
        .parse()
        .map_err(|_| QueryError::Usage(format!("{name} must be a whole number, not {value:?}")))
}

fn parse_options(args: &[String]) -> QueryResult<Options> {
    let mut options = Options::default();
    // Accept `--name=value` as well as `--name value`.
    let args: Vec<String> = args
        .iter()
        .flat_map(|arg| match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => {
                vec![name.to_owned(), value.to_owned()]
            }
            _ => vec![arg.clone()],
        })
        .collect();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = |name: &str| {
            iter.next()
                .cloned()
                .ok_or_else(|| QueryError::Usage(format!("{name} needs a value")))
        };
        match arg.as_str() {
            "--db" => options.db = Some(PathBuf::from(value("--db")?)),
            "--hub" => options.hub_url = Some(value("--hub")?),
            "--hub-machine" => options.hub_machine = Some(value("--hub-machine")?),
            "--format" => {
                let format = value("--format")?;
                options.text = match format.as_str() {
                    "json" => false,
                    "text" => true,
                    other => {
                        return Err(QueryError::Usage(format!(
                            "--format must be json or text, not {other:?}"
                        )));
                    }
                };
            }
            "--query" => options.query = Some(value("--query")?),
            "--project" => options.project = Some(value("--project")?),
            "--path" => options.path = Some(value("--path")?),
            "--since" => options.since = Some(value("--since")?),
            "--until" => options.until = Some(value("--until")?),
            "--harness" => options.harnesses.push(value("--harness")?),
            "--machine" => options.machines.push(value("--machine")?),
            "--include-tools" => options.include_tools = true,
            "--limit" => options.limit = Some(number("--limit", &value("--limit")?)?),
            "--chars" => options.chars = Some(number("--chars", &value("--chars")?)?),
            "--cursor" => options.cursor = Some(value("--cursor")?),
            "--session" => options.session = Some(value("--session")?),
            "--ref" => options.reference = Some(value("--ref")?),
            "--after-index" => {
                options.after_index = Some(number("--after-index", &value("--after-index")?)?);
            }
            "--index" => options.index = Some(number("--index", &value("--index")?)?),
            "--text-offset" => {
                options.text_offset = Some(number("--text-offset", &value("--text-offset")?)?);
            }
            "--export-format" => options.export_format = Some(value("--export-format")?),
            "--max-chars" => {
                options.max_chars = Some(number("--max-chars", &value("--max-chars")?)?);
            }
            "--max-messages" => {
                options.max_messages = Some(number("--max-messages", &value("--max-messages")?)?);
            }
            other => return Err(QueryError::Usage(format!("unknown option {other}"))),
        }
    }
    Ok(options)
}

fn bounded(name: &str, value: Option<i64>, default: i64, low: i64, high: i64) -> QueryResult<i64> {
    let value = value.unwrap_or(default);
    if (low..=high).contains(&value) {
        Ok(value)
    } else {
        Err(QueryError::Usage(format!(
            "{name} must be between {low} and {high}, not {value}"
        )))
    }
}

/// The single-line JSON a failed query writes to stderr.
fn error_json(error: &QueryError) -> Value {
    json!({
        "error": error.message(),
        "code": error.code(),
        "read_only": true,
        "exit_code": error.exit_code(),
    })
}

/// Run `query <command> ...`; returns the process exit code.
pub fn run(args: &[String], out: &mut impl Write, err: &mut impl Write) -> i32 {
    let Some(command) = args.first() else {
        let _ = write!(out, "{USAGE}");
        return 0;
    };
    if matches!(command.as_str(), "help" | "--help" | "-h") {
        let _ = write!(out, "{USAGE}");
        return 0;
    }
    let result = parse_options(&args[1..]).and_then(|options| {
        if options.hub_url.is_some() {
            let payload = remote_execute(args, &options)?;
            return Ok((payload, options.text));
        }
        let database = match &options.db {
            Some(path) => path.clone(),
            None => default_viewer_database().ok_or_else(|| {
                QueryError::Usage("Cannot locate user database; pass --db FILE".to_owned())
            })?,
        };
        let conn = open_read_only(&database)?;
        let payload = execute(&conn, command, &options);
        let _ = conn.execute_batch("rollback");
        let mut payload = payload?;
        let mut envelope = Map::new();
        envelope.insert("contract".to_owned(), json!(QUERY_CONTRACT));
        envelope.insert("version".to_owned(), json!(QUERY_CONTRACT_VERSION));
        envelope.insert("command".to_owned(), json!(command));
        envelope.insert("database".to_owned(), json!(database.display().to_string()));
        envelope.insert("read_only".to_owned(), json!(true));
        if let Value::Object(fields) = &mut payload {
            envelope.append(fields);
        }
        Ok((Value::Object(envelope), options.text))
    });
    match result {
        Ok((value, text)) => {
            let rendered = if text {
                render_text(&value)
            } else {
                value.to_string()
            };
            let _ = writeln!(out, "{rendered}");
            0
        }
        Err(error) => {
            let _ = writeln!(err, "{}", error_json(&error));
            if matches!(error, QueryError::Usage(_)) {
                let _ = write!(err, "\n{USAGE}");
            }
            error.exit_code()
        }
    }
}

fn remote_execute(args: &[String], options: &Options) -> QueryResult<Value> {
    if options.db.is_some() {
        return Err(QueryError::Usage(
            "--hub and --db cannot be combined".to_owned(),
        ));
    }
    let machine = options
        .hub_machine
        .as_deref()
        .ok_or_else(|| QueryError::Usage("--hub-machine is required with --hub".to_owned()))?;
    let url = options.hub_url.as_deref().unwrap().trim_end_matches('/');
    if !url.starts_with("https://")
        && !url.starts_with("http://127.0.0.1:")
        && !url.starts_with("http://localhost:")
        && !url.starts_with("http://[::1]:")
    {
        return Err(QueryError::Usage(
            "hub URL must use HTTPS, except a loopback listener".to_owned(),
        ));
    }
    let token = std::env::var("CODEX_SESSIONS_HUB_OWNER_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            QueryError::Usage(
                "CODEX_SESSIONS_HUB_OWNER_TOKEN is required for hub queries".to_owned(),
            )
        })?;
    let mut forwarded = vec![args[0].clone()];
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        let special = ["--hub", "--hub-machine", "--format"];
        if special.iter().any(|name| arg == name) {
            index += 2;
            continue;
        }
        if special
            .iter()
            .any(|name| arg.starts_with(&format!("{name}=")))
        {
            index += 1;
            continue;
        }
        forwarded.push(arg.clone());
        index += 1;
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HUB_QUERY_CLIENT_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut response = agent
        .post(format!("{url}/v1/query"))
        .header("Authorization", format!("Bearer {token}"))
        .send_json(json!({
            "protocol": crate::hub_server::HUB_PROTOCOL_VERSION,
            "machine": machine,
            "args": forwarded,
        }))
        .map_err(|error| match error {
            ureq::Error::Timeout(_) => QueryError::TimedOut(format!(
                "the hub did not answer within {} seconds; it may be unreachable or overloaded",
                HUB_QUERY_CLIENT_TIMEOUT.as_secs()
            )),
            other => QueryError::Failed(format!("hub query failed: {other}")),
        })?;
    let status = response.status().as_u16();
    let payload: Option<Value> = response.body_mut().read_json().ok();
    if !(200..300).contains(&status) {
        return Err(hub_query_error(status, payload.as_ref()));
    }
    let payload =
        payload.ok_or_else(|| QueryError::Failed("hub returned invalid JSON".to_owned()))?;
    if payload["contract"] != QUERY_CONTRACT || payload["version"] != QUERY_CONTRACT_VERSION {
        return Err(QueryError::Refused(
            "hub query contract version differs from this collector".to_owned(),
        ));
    }
    Ok(payload)
}

/// The hub's error reply as the error the same query raises locally. A hub
/// that predates error codes is classified by its HTTP status.
fn hub_query_error(status: u16, payload: Option<&Value>) -> QueryError {
    let message = payload
        .and_then(|value| value["error"].as_str())
        .unwrap_or("no error details");
    let message = format!("hub query failed (HTTP {status}): {message}");
    if let Some(error) = payload
        .and_then(|value| value["code"].as_str())
        .and_then(|code| QueryError::from_code(code, message.clone()))
    {
        return error;
    }
    match status {
        400 => QueryError::Usage(message),
        401 | 403 | 409 => QueryError::Refused(message),
        404 => QueryError::NotFound(message),
        408 | 504 => QueryError::TimedOut(message),
        _ => QueryError::Failed(message),
    }
}

/// Open without write access. `query_only` also blocks writes through this
/// connection, and a progress handler bounds the time any statement may run.
pub fn open_read_only(path: &Path) -> QueryResult<Connection> {
    if !path.is_file() {
        return Err(QueryError::NotFound(format!(
            "No database at {}. Pass --db FILE, or let the viewer or a collector create it; a missing database is not empty history.",
            path.display()
        )));
    }
    crate::store::connection::ensure()?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(3))?;
    conn.pragma_update(None, "query_only", "on")?;
    let deadline = Instant::now() + QUERY_TIME_LIMIT;
    conn.progress_handler(10_000, Some(move || Instant::now() > deadline))?;
    let has_views: bool = conn
        .query_row(
            "select 1 from sqlite_schema where type = 'view' and name = 'history_sessions'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_views {
        let version = last_applied_version(&conn)?;
        return Err(QueryError::Refused(format!(
            "{} is at schema version {version}; history queries need schema {VIEWS_SCHEMA_VERSION}. Open the viewer (or run a collector on a standalone database) once to upgrade it.",
            path.display()
        )));
    }
    // One snapshot for every statement of the command.
    conn.execute_batch("begin")?;
    Ok(conn)
}

fn execute(conn: &Connection, command: &str, options: &Options) -> QueryResult<Value> {
    match command {
        "status" => status(conn),
        "projects" => projects(conn, options),
        "sessions" => sessions(conn, options),
        "search" => search(conn, options),
        "session" => session(conn, options),
        "messages" => messages(conn, options),
        "message" => message(conn, options),
        "export" => export(conn, options),
        other => Err(QueryError::Usage(format!(
            "unknown query command {other:?}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Rows, cursors, filters

fn json_value(row: &Row<'_>, index: usize) -> rusqlite::Result<Value> {
    Ok(match row.get::<_, SqlValue>(index)? {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(value) => json!(value),
        SqlValue::Real(value) => json!(value),
        SqlValue::Text(value) => json!(value),
        SqlValue::Blob(value) => json!(format!("<{} bytes>", value.len())),
    })
}

/// Rows as JSON objects keyed by column name, in column order.
fn select_rows(
    conn: &Connection,
    sql: &str,
    values: &[SqlValue],
) -> QueryResult<Vec<Map<String, Value>>> {
    let mut statement = conn.prepare(sql)?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        let mut map = Map::new();
        for (index, name) in names.iter().enumerate() {
            map.insert(name.clone(), json_value(row, index)?);
        }
        Ok(map)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// Opaque keyset cursor: the sort key of the last returned row, tagged with
/// the command and a fingerprint of the query and filters, so a cursor only
/// continues the result set that produced it. The page size may change.
fn encode_cursor(command: &str, scope: &str, key: &[Value]) -> String {
    hex_encode(json!([command, scope, key]).to_string().as_bytes())
}

fn decode_cursor(command: &str, scope: &str, cursor: &str) -> QueryResult<Vec<Value>> {
    let invalid = || {
        QueryError::Usage(
            "--cursor does not continue this query; repeat the same command and filters that returned it".to_owned(),
        )
    };
    let bytes = hex_decode(cursor).ok_or_else(invalid)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    match value {
        Value::Array(mut items)
            if items.len() == 3 && items[0] == json!(command) && items[1] == json!(scope) =>
        {
            match items.pop() {
                Some(Value::Array(key)) => Ok(key),
                _ => Err(invalid()),
            }
        }
        _ => Err(invalid()),
    }
}

/// What a cursor may continue: the search text, filters, and tool option.
fn cursor_scope(options: &Options) -> String {
    let scope = json!([
        options.query,
        Filters::describe(options),
        options.include_tools,
    ]);
    crate::dart::sha256_hex(scope.to_string().as_bytes())[..16].to_owned()
}

fn sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Number(number) => number.as_i64().map_or_else(
            || SqlValue::Real(number.as_f64().unwrap_or(0.0)),
            SqlValue::Integer,
        ),
        Value::String(text) => SqlValue::Text(text.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

/// `2026-09-01` (UTC midnight) or a timestamp with `Z` or an offset.
fn parse_instant(name: &str, value: &str) -> QueryResult<String> {
    let trimmed = value.trim();
    let is_date = trimmed.len() == 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    let candidate = if is_date {
        format!("{trimmed}T00:00:00Z")
    } else {
        let tail = trimmed.rsplit(['T', ' ']).next().unwrap_or("");
        let has_zone = tail.ends_with(['Z', 'z'])
            || tail.contains('+')
            || tail[1.min(tail.len())..].contains('-');
        if !trimmed.contains(['T', ' ']) || !has_zone {
            return Err(QueryError::Usage(format!(
                "{name} needs a UTC date (2026-09-01) or a timestamp with Z or an offset, not {value:?}"
            )));
        }
        trimmed.to_owned()
    };
    DartDateTime::try_parse(&candidate)
        .map(DartDateTime::to_iso8601)
        .ok_or_else(|| QueryError::Usage(format!("{name} is not a valid time: {value:?}")))
}

struct Filters {
    clauses: Vec<String>,
    values: Vec<SqlValue>,
    /// How many leading `clauses` (and their values) restrict sessions only;
    /// the rest compare the time column.
    session_clause_count: usize,
    session_value_count: usize,
}

impl Filters {
    /// Session-scope filters over `h` (history_sessions); dates apply to
    /// `time_column`. Session-scope clauses come first.
    fn new(options: &Options, time_column: &str) -> QueryResult<Self> {
        let mut filters = Self {
            clauses: Vec::new(),
            values: Vec::new(),
            session_clause_count: 0,
            session_value_count: 0,
        };
        if let Some(project) = &options.project {
            filters
                .clauses
                .push("coalesce(h.project, '') = ? collate nocase".to_owned());
            filters.values.push(SqlValue::Text(project.clone()));
        }
        if let Some(path) = &options.path {
            let path = path.replace('\\', "/").trim_end_matches('/').to_lowercase();
            if path.is_empty() {
                return Err(QueryError::Usage("--path must not be empty".to_owned()));
            }
            let expr = "lower(replace(coalesce(nullif(h.working_directory_platform, ''), h.working_directory, ''), char(92), '/'))";
            let mut alternatives = Vec::new();
            for form in path_forms(&path) {
                alternatives.push(format!("{expr} = ? or substr({expr}, 1, ?) = ?"));
                filters.values.push(SqlValue::Text(form.clone()));
                filters
                    .values
                    .push(SqlValue::Integer(form.chars().count() as i64 + 1));
                filters.values.push(SqlValue::Text(format!("{form}/")));
            }
            filters
                .clauses
                .push(format!("({})", alternatives.join(" or ")));
        }
        for (column, list) in [
            ("h.harness", &options.harnesses),
            ("h.machine_id", &options.machines),
        ] {
            if !list.is_empty() {
                filters.clauses.push(format!(
                    "{column} in ({})",
                    vec!["?"; list.len()].join(", ")
                ));
                filters
                    .values
                    .extend(list.iter().cloned().map(SqlValue::Text));
            }
        }
        filters.session_clause_count = filters.clauses.len();
        filters.session_value_count = filters.values.len();
        let since = options
            .since
            .as_deref()
            .map(|value| parse_instant("--since", value))
            .transpose()?;
        let until = options
            .until
            .as_deref()
            .map(|value| parse_instant("--until", value))
            .transpose()?;
        if let (Some(since), Some(until)) = (&since, &until)
            && since >= until
        {
            return Err(QueryError::Usage(
                "--since must be earlier than --until".to_owned(),
            ));
        }
        if let Some(since) = since {
            filters
                .clauses
                .push(format!("julianday({time_column}) >= julianday(?)"));
            filters.values.push(SqlValue::Text(since));
        }
        if let Some(until) = until {
            filters
                .clauses
                .push(format!("julianday({time_column}) < julianday(?)"));
            filters.values.push(SqlValue::Text(until));
        }
        Ok(filters)
    }

    /// The clauses and values that restrict sessions only.
    fn session_scope(&self) -> (&[String], &[SqlValue]) {
        (
            &self.clauses[..self.session_clause_count],
            &self.values[..self.session_value_count],
        )
    }

    fn describe(options: &Options) -> Value {
        json!({
            "project": options.project,
            "path": options.path,
            "since": options.since,
            "until": options.until,
            "harness": options.harnesses,
            "machine": options.machines,
        })
    }
}

/// A folder as Windows sessions record it (`f:/x`) and as WSL sessions do
/// (`/mnt/f/x`); both name the same place.
fn path_forms(path: &str) -> Vec<String> {
    let mut forms = vec![path.to_owned()];
    let bytes = path.as_bytes();
    if let Some(rest) = path.strip_prefix("/mnt/")
        && let Some(drive) = rest.chars().next()
        && drive.is_ascii_alphabetic()
        && (rest.len() == 1 || rest.as_bytes()[1] == b'/')
    {
        forms.push(format!("{drive}:{}", &rest[1..]));
    } else if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        forms.push(format!("/mnt/{}{}", &path[..1], &path[2..]));
    }
    forms
}

/// Literal words for FTS5, combined with AND; never raw FTS syntax.
fn fts_query(text: &str) -> QueryResult<String> {
    if text.chars().count() > MAX_QUERY_CHARS {
        return Err(QueryError::Usage(format!(
            "--query is longer than {MAX_QUERY_CHARS} characters"
        )));
    }
    let words: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    if words.is_empty() || words.len() > MAX_QUERY_WORDS {
        return Err(QueryError::Usage(format!(
            "--query needs 1 to {MAX_QUERY_WORDS} words; it is matched as literal words, not SQL or FTS syntax"
        )));
    }
    Ok(words
        .iter()
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" AND "))
}

fn take_chars(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (text[..end].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

// ---------------------------------------------------------------------------
// Session references

/// A `history://MACHINE/HARNESS/SESSION[#INDEX]` reference or a bare session
/// ID / row ID.
fn resolve_session(conn: &Connection, reference: &str) -> QueryResult<Map<String, Value>> {
    let session_part = reference;
    let rows = if let Some(rest) = session_part.strip_prefix("history://") {
        let mut parts = rest.splitn(3, '/');
        let (Some(machine), Some(harness), Some(key)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(QueryError::Usage(format!(
                "{reference:?} is not a history://MACHINE/HARNESS/SESSION reference"
            )));
        };
        select_rows(
            conn,
            "select * from history_sessions where machine_id = ? and harness = ? and session_key = ?",
            &[
                SqlValue::Text(machine.to_owned()),
                SqlValue::Text(harness.to_owned()),
                SqlValue::Text(key.to_owned()),
            ],
        )?
    } else {
        select_rows(
            conn,
            "select * from history_sessions where session_key = ? or row_id = ? order by reference limit 10",
            &[
                SqlValue::Text(session_part.to_owned()),
                SqlValue::Text(session_part.to_owned()),
            ],
        )?
    };
    match rows.len() {
        0 => Err(QueryError::NotFound(format!(
            "No collected session matches {reference:?}. It may belong to another database or has not been collected."
        ))),
        1 => Ok(rows.into_iter().next().expect("one row")),
        _ => Err(QueryError::Usage(format!(
            "{reference:?} matches several sessions; use one of these references: {}",
            rows.iter()
                .map(|row| row["reference"].as_str().unwrap_or("").to_owned())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Split `...#N` into the session part and the message index.
fn split_message_reference(reference: &str) -> (&str, Option<i64>) {
    if let Some((session, index)) = reference.rsplit_once('#')
        && !index.is_empty()
        && index.bytes().all(|byte| byte.is_ascii_digit())
    {
        return (session, index.parse().ok());
    }
    (reference, None)
}

fn session_reference_option(options: &Options) -> QueryResult<(String, Option<i64>)> {
    match (&options.session, &options.reference) {
        (Some(session), None) => Ok((session.clone(), None)),
        (None, Some(reference)) => {
            let (session, index) = split_message_reference(reference);
            Ok((session.to_owned(), index))
        }
        (Some(_), Some(_)) => Err(QueryError::Usage(
            "use either --session or --ref, not both".to_owned(),
        )),
        (None, None) => Err(QueryError::Usage("--session REF is required".to_owned())),
    }
}

const SESSION_SUMMARY_COLUMNS: &str =
    "h.reference, h.machine_id, h.harness, h.session_key, h.session_id,
    h.title, h.thread_name, h.project, h.environment, h.working_directory, h.source_state,
    h.started_at_utc, h.last_message_at_utc, h.last_parsed_utc, h.message_count,
    h.tool_call_count, h.total_tokens";

// ---------------------------------------------------------------------------
// Commands

fn status(conn: &Connection) -> QueryResult<Value> {
    let harnesses = select_rows(
        conn,
        "select harness, machine_id, count(*) as sessions, max(activity_at_utc) as last_activity_utc
         from history_sessions group by harness, machine_id order by harness, machine_id",
        &[],
    )?;
    let backfill = select_rows(
        conn,
        "select key, value from app_metadata where key like 'message_search.backfill.%' order by key limit 20",
        &[],
    )?;
    let mut backfill_map = Map::new();
    for row in backfill {
        if let (Some(key), Some(value)) = (row["key"].as_str(), row.get("value")) {
            backfill_map.insert(key.to_owned(), value.clone());
        }
    }
    Ok(json!({
        "sqlite_version": rusqlite::version(),
        "schema_version": last_applied_version(conn)?,
        "database_owner": metadata(conn, "database_owner")?.unwrap_or_else(|| "viewer".to_owned()),
        "machine_id": metadata(conn, "machine_id")?,
        "harnesses": harnesses,
        "message_search_backfill": backfill_map,
        "message_search_index": message_search_index(&backfill_map),
        "tool_output_search_enabled": metadata(conn, "tool_output_search.enabled")?.as_deref() == Some("1"),
        "coverage_note": "Reports the existing index only. Sources not yet collected, or changed since the last scan, are not included.",
    }))
}

/// Readiness of the message full-text index. Migration 012 rebuilt the index
/// empty and recorded the highest message row ID then present as the legacy
/// backfill target; messages above it are indexed by an insert trigger. A
/// target of 0 means no message predates the index, so no backfill is needed
/// and the raw `message_search_backfill` counters (0 and -1) are not progress.
fn message_search_index(backfill: &Map<String, Value>) -> Value {
    let number = |key: &str| {
        backfill
            .get(&format!("message_search.backfill.{key}"))
            .and_then(Value::as_str)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(0)
    };
    let target = number("target_message_rowid");
    let last = number("last_message_rowid");
    let (backfill_state, ready, note) = if target <= 0 {
        (
            "not_needed",
            true,
            "Every message is indexed when it is stored; no message predates the index.",
        )
    } else if last >= target {
        (
            "complete",
            true,
            "Messages that predate the index were backfilled; newer messages are indexed when stored.",
        )
    } else {
        (
            "in_progress",
            false,
            "Messages with row IDs above backfilled_through_rowid up to target_rowid are not searchable yet; the viewer backfills them in batches.",
        )
    };
    json!({
        "ready": ready,
        "legacy_backfill": backfill_state,
        "backfilled_through_rowid": last.min(target.max(0)),
        "target_rowid": target.max(0),
        "note": note,
    })
}

fn projects(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let limit = bounded("--limit", options.limit, 50, 1, 200)?;
    let mut values: Vec<SqlValue> = Vec::new();
    let mut keyset = String::new();
    if let Some(cursor) = &options.cursor {
        let key = decode_cursor("projects", "", cursor)?;
        if key.len() != 2 {
            return Err(QueryError::Usage(
                "--cursor is not a cursor this command returned".to_owned(),
            ));
        }
        keyset = "having (sort_name, project) > (?, ?)".to_owned();
        values.extend(key.iter().map(sql_value));
    }
    values.push(SqlValue::Integer(limit + 1));
    let mut rows = select_rows(
        conn,
        &format!(
            "select project, lower(project) as sort_name, count(*) as sessions,
               max(activity_at_utc) as last_activity_utc,
               group_concat(distinct harness) as harnesses
             from history_sessions where coalesce(project, '') <> ''
             group by project {keyset}
             order by sort_name, project limit ?"
        ),
        &values,
    )?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next = has_more.then(|| {
        let last = rows.last().expect("a full page");
        encode_cursor(
            "projects",
            "",
            &[last["sort_name"].clone(), last["project"].clone()],
        )
    });
    for row in &mut rows {
        row.remove("sort_name");
    }
    Ok(json!({"results": rows, "has_more": has_more, "next_cursor": next}))
}

fn sessions(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let limit = bounded("--limit", options.limit, 20, 1, 100)?;
    let filters = Filters::new(options, "h.activity_at_utc")?;
    let mut clauses = filters.clauses.clone();
    let mut values = filters.values.clone();
    if let Some(cursor) = &options.cursor {
        let key = decode_cursor("sessions", &cursor_scope(options), cursor)?;
        if key.len() != 4 {
            return Err(QueryError::Usage(
                "--cursor is not a cursor this command returned".to_owned(),
            ));
        }
        clauses.push(
            "(coalesce(h.activity_at_utc, '') < ? or (coalesce(h.activity_at_utc, '') = ?
               and (h.harness, h.machine_id, h.session_key) > (?, ?, ?)))"
                .to_owned(),
        );
        values.push(sql_value(&key[0]));
        values.extend(key.iter().map(sql_value));
    }
    values.push(SqlValue::Integer(limit + 1));
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!("where {}", clauses.join(" and "))
    };
    let mut rows = select_rows(
        conn,
        &format!(
            "select {SESSION_SUMMARY_COLUMNS}, coalesce(h.activity_at_utc, '') as sort_time
             from history_sessions h {where_clause}
             order by sort_time desc, h.harness, h.machine_id, h.session_key limit ?"
        ),
        &values,
    )?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next = has_more.then(|| {
        let last = rows.last().expect("a full page");
        encode_cursor(
            "sessions",
            &cursor_scope(options),
            &[
                last["sort_time"].clone(),
                last["harness"].clone(),
                last["machine_id"].clone(),
                last["session_key"].clone(),
            ],
        )
    });
    for row in &mut rows {
        row.remove("sort_time");
    }
    Ok(json!({
        "filters": Filters::describe(options),
        "results": rows,
        "has_more": has_more,
        "next_cursor": next,
    }))
}

/// Plan choice for a session-filtered search, in units of one message index
/// entry. Reading a hit from the FTS side costs a random `messages` row read
/// and a session lookup (`HIT_COST`); starting from sessions costs one index
/// seek per session (`SESSION_SEEK_COST`) plus one entry per message. Fitted
/// on a 2.3M-message database (see `search_plan`).
const HIT_COST: i64 = 8;
const SESSION_SEEK_COST: i64 = 20;
/// The session ID set pays off over re-checking the filters on each hit only
/// when it is this many times smaller than the hit count.
const SESSION_SET_MAX_SHARE: i64 = 4;
/// Below this many full-text hits the hit list is always the cheaper driver.
const SESSION_DRIVEN_SEARCH_MIN_HITS: i64 = 2_000;

/// Where `search` finds its candidate messages. Every plan returns the same
/// rows; the choice only changes how many rows SQLite reads.
#[derive(Clone, Debug, PartialEq)]
enum SearchPlan {
    /// From the full-text hits, applying every filter to each hit. Used
    /// without session filters, or when the hits are few.
    Hits,
    /// From the full-text hits, keeping those in the listed sessions (a JSON
    /// array of row IDs that match the session filters).
    HitsInSessions(String),
    /// From the listed sessions' messages, keeping full-text hits.
    Sessions(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PlanKind {
    Hits,
    HitsInSessions,
    Sessions,
}

/// The cheaper plan for `hits` full-text hits when the session filters match
/// `sessions` sessions holding `messages` messages.
fn plan_kind(hits: i64, sessions: i64, messages: i64) -> PlanKind {
    let from_sessions = messages.saturating_add(sessions.saturating_mul(SESSION_SEEK_COST));
    if from_sessions < hits.saturating_mul(HIT_COST) {
        PlanKind::Sessions
    } else if sessions.saturating_mul(SESSION_SET_MAX_SHARE) < hits {
        PlanKind::HitsInSessions
    } else {
        PlanKind::Hits
    }
}

/// The row IDs (as a JSON array) and message total of the sessions that
/// match the session filters.
fn candidate_sessions(conn: &Connection, filters: &Filters) -> QueryResult<(String, i64, i64)> {
    let (clauses, values) = filters.session_scope();
    let mut statement = conn.prepare(&format!(
        "select h.row_id, coalesce(h.message_count, 0) from history_sessions h where {}",
        clauses.join(" and ")
    ))?;
    let mut ids = Vec::new();
    let mut messages: i64 = 0;
    let mut rows = statement.query(params_from_iter(values.iter()))?;
    while let Some(row) = rows.next()? {
        ids.push(row.get::<_, String>(0)?);
        messages = messages.saturating_add(row.get::<_, i64>(1)?);
    }
    let sessions = ids.len() as i64;
    Ok((Value::from(ids).to_string(), sessions, messages))
}

/// Session filters (project, path, harness, machine) are evaluated once per
/// session here, never per hit; `--path` alone costs several string
/// functions per row.
fn search_plan(conn: &Connection, fts: &str, filters: &Filters) -> QueryResult<SearchPlan> {
    if filters.session_scope().0.is_empty() {
        return Ok(SearchPlan::Hits);
    }
    let hits: i64 = conn.query_row(
        "select count(*) from message_search where message_search match ?",
        [fts],
        |row| row.get(0),
    )?;
    if hits < SESSION_DRIVEN_SEARCH_MIN_HITS {
        return Ok(SearchPlan::Hits);
    }
    let (ids, sessions, messages) = candidate_sessions(conn, filters)?;
    Ok(match plan_kind(hits, sessions, messages) {
        PlanKind::Sessions => SearchPlan::Sessions(ids),
        PlanKind::HitsInSessions => SearchPlan::HitsInSessions(ids),
        PlanKind::Hits => SearchPlan::Hits,
    })
}

/// The validated search inputs.
struct SearchRequest<'a> {
    text: &'a str,
    fts: String,
    limit: i64,
    chars: i64,
    filters: Filters,
}

impl<'a> SearchRequest<'a> {
    fn new(options: &'a Options) -> QueryResult<Self> {
        let text = options
            .query
            .as_deref()
            .ok_or_else(|| QueryError::Usage("search needs --query TEXT".to_owned()))?;
        Ok(Self {
            text,
            fts: fts_query(text)?,
            limit: bounded("--limit", options.limit, 10, 1, 50)?,
            chars: bounded("--chars", options.chars, 300, 40, 2000)?,
            filters: Filters::new(options, "m.created_at_utc")?,
        })
    }
}

/// The statement and its values for one search page under `plan`.
fn search_sql(
    request: &SearchRequest<'_>,
    options: &Options,
    plan: SearchPlan,
) -> QueryResult<(String, Vec<SqlValue>)> {
    let filters = &request.filters;
    let snippet_tokens = (request.chars / 6).clamp(8, 64);
    // Phase one (`page`) picks the page from narrow columns only: `m` is the
    // `messages` table and `h` the one session lookup per candidate. Message
    // text, its length and the snippet are read in phase two, for the page.
    // Placeholders are numbered in text order, so values follow the SQL.
    let (session_clauses, session_values) = filters.session_scope();
    let time_clauses = &filters.clauses[session_clauses.len()..];
    let time_values = &filters.values[session_values.len()..];
    let mut ctes = String::new();
    let mut clauses = Vec::new();
    let mut values = Vec::new();
    let source = match plan {
        SearchPlan::Hits => {
            clauses.push("message_search match ?".to_owned());
            values.push(SqlValue::Text(request.fts.clone()));
            clauses.extend(session_clauses.iter().cloned());
            values.extend(session_values.iter().cloned());
            "message_search join messages m on m.id = message_search.rowid
             join history_sessions h on h.row_id = m.session_id"
        }
        SearchPlan::HitsInSessions(ids) => {
            clauses.push("message_search match ?".to_owned());
            clauses.push("m.session_id in (select value from json_each(?))".to_owned());
            values.push(SqlValue::Text(request.fts.clone()));
            values.push(SqlValue::Text(ids));
            "message_search join messages m on m.id = message_search.rowid
             join history_sessions h on h.row_id = m.session_id"
        }
        SearchPlan::Sessions(ids) => {
            ctes.push_str(
                "hits(id) as materialized (
                   select rowid from message_search where message_search match ?),",
            );
            // `+` keeps the hit set a filter checked from the index entry, not
            // a driver: candidates come from each session's message index.
            // `cross join` fixes the order: sessions, their messages, then
            // the session row for the sort key.
            clauses.push("+m.id in hits".to_owned());
            values.push(SqlValue::Text(request.fts.clone()));
            values.push(SqlValue::Text(ids));
            "json_each(?) as candidate
             cross join messages m on m.session_id = candidate.value
             cross join history_sessions h on h.row_id = m.session_id"
        }
    };
    if !options.include_tools {
        clauses.push("m.author_type in ('user', 'assistant')".to_owned());
    }
    clauses.extend(time_clauses.iter().cloned());
    values.extend(time_values.iter().cloned());
    if let Some(cursor) = &options.cursor {
        let key = decode_cursor("search", &cursor_scope(options), cursor)?;
        if key.len() != 5 {
            return Err(QueryError::Usage(
                "--cursor is not a cursor this command returned".to_owned(),
            ));
        }
        clauses.push(
            "(coalesce(m.created_at_utc, '') < ? or (coalesce(m.created_at_utc, '') = ?
               and (h.harness, h.machine_id, h.session_key, m.message_index) > (?, ?, ?, ?)))"
                .to_owned(),
        );
        values.push(sql_value(&key[0]));
        values.extend(key.iter().map(sql_value));
    }
    values.push(SqlValue::Integer(request.limit + 1));
    values.push(SqlValue::Integer(snippet_tokens));
    values.push(SqlValue::Text(request.fts.clone()));
    let sql = format!(
        "with {ctes} page as materialized (
           select m.id as message_rowid, coalesce(m.created_at_utc, '') as sort_time,
             h.harness as sort_harness, h.machine_id as sort_machine_id,
             h.session_key as sort_session_key, m.message_index as sort_index
           from {source}
           where {}
           order by sort_time desc, h.harness, h.machine_id, h.session_key, m.message_index
           limit ?
         )
         select m.reference, m.session_reference, m.message_index, m.author_type,
           m.created_at_utc,
           (select snippet(message_search, 0, '[', ']', '...', ?)
              from message_search
              where message_search match ? and message_search.rowid = page.message_rowid)
             as excerpt,
           length(coalesce(m.content_plain, '')) as content_length,
           m.content_truncated as source_content_truncated,
           h.title, h.project, h.harness, h.machine_id, h.session_key, h.environment,
           h.working_directory, h.last_parsed_utc,
           page.sort_time
         from page
         join history_messages m on m.message_rowid = page.message_rowid
         join history_sessions h on h.row_id = m.session_row_id
         order by page.sort_time desc, page.sort_harness, page.sort_machine_id,
           page.sort_session_key, page.sort_index",
        clauses.join(" and ")
    );
    Ok((sql, values))
}

fn search(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let request = SearchRequest::new(options)?;
    let plan = search_plan(conn, &request.fts, &request.filters)?;
    search_with_plan(conn, options, &request, plan)
}

fn search_with_plan(
    conn: &Connection,
    options: &Options,
    request: &SearchRequest<'_>,
    plan: SearchPlan,
) -> QueryResult<Value> {
    let (sql, values) = search_sql(request, options, plan)?;
    let (text, limit, chars) = (request.text, request.limit, request.chars);
    let mut rows = select_rows(conn, &sql, &values)?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next = has_more.then(|| {
        let last = rows.last().expect("a full page");
        encode_cursor(
            "search",
            &cursor_scope(options),
            &[
                last["sort_time"].clone(),
                last["harness"].clone(),
                last["machine_id"].clone(),
                last["session_key"].clone(),
                last["message_index"].clone(),
            ],
        )
    });
    for row in &mut rows {
        row.remove("sort_time");
        let excerpt = row["excerpt"].as_str().unwrap_or("").to_owned();
        let (excerpt, cut) = take_chars(&excerpt, chars as usize);
        row.insert("excerpt".to_owned(), json!(excerpt));
        // A snippet is always a window of the message.
        row.insert("excerpt_is_partial".to_owned(), json!(true));
        row.insert("excerpt_cut_at_chars".to_owned(), json!(cut));
    }
    Ok(json!({
        "query": text,
        "filters": Filters::describe(options),
        "include_tools": options.include_tools,
        "results": rows,
        "has_more": has_more,
        "next_cursor": next,
    }))
}

fn session(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let (reference, _) = session_reference_option(options)?;
    let summary = resolve_session(conn, &reference)?;
    let row_id = summary["row_id"].as_str().unwrap_or("").to_owned();
    let usage = select_rows(
        conn,
        "select model, count(*) as events, sum(input_tokens) as input_tokens,
           sum(cached_input_tokens) as cached_input_tokens,
           sum(cache_write_input_tokens) as cache_write_input_tokens,
           sum(output_tokens) as output_tokens,
           sum(reasoning_output_tokens) as reasoning_output_tokens,
           sum(total_tokens) as total_tokens
         from usage_events where session_row_id = ? and branch_scope = 'local'
         group by model order by model",
        &[SqlValue::Text(row_id.clone())],
    )?;
    let tools = select_rows(
        conn,
        "select tool_name, count(*) as calls, sum(case when error_message is not null or status = 'error' then 1 else 0 end) as errors
         from history_tool_calls where session_row_id = ? group by tool_name order by calls desc, tool_name limit 50",
        &[SqlValue::Text(row_id)],
    )?;
    let mut summary = summary;
    summary.remove("row_id");
    for key in ["title", "summary", "thread_name"] {
        if let Some(Value::String(text)) = summary.get(key) {
            let (bounded_text, _) = take_chars(text, 2000);
            summary.insert(key.to_owned(), json!(bounded_text));
        }
    }
    Ok(json!({
        "session": summary,
        "local_usage_by_model": usage,
        "usage_note": "Token counts of the session's own requests. Costs are not included; the viewer prices usage.",
        "tools": tools,
    }))
}

fn message_rows(
    conn: &Connection,
    row_id: &str,
    after_index: i64,
    include_tools: bool,
    limit: i64,
) -> QueryResult<Vec<Map<String, Value>>> {
    let tools = if include_tools {
        ""
    } else {
        "and author_type in ('user', 'assistant')"
    };
    select_rows(
        conn,
        &format!(
            "select reference, message_index, author_type, raw_type, created_at_utc, model,
               content_plain, content_truncated as source_content_truncated, token_total
             from history_messages
             where session_row_id = ? and message_index > ? {tools}
             order by message_index limit ?"
        ),
        &[
            SqlValue::Text(row_id.to_owned()),
            SqlValue::Integer(after_index),
            SqlValue::Integer(limit + 1),
        ],
    )
}

fn messages(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let (reference, _) = session_reference_option(options)?;
    let summary = resolve_session(conn, &reference)?;
    let row_id = summary["row_id"].as_str().unwrap_or("");
    let limit = bounded("--limit", options.limit, 20, 1, 100)?;
    let chars = bounded("--chars", options.chars, 1200, 100, 8000)?;
    let after = bounded(
        "--after-index",
        options.after_index,
        -1,
        -1,
        i64::from(i32::MAX),
    )?;
    let mut rows = message_rows(conn, row_id, after, options.include_tools, limit)?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    for row in &mut rows {
        let content = row
            .remove("content_plain")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let length = content.chars().count();
        let (excerpt, cut) = take_chars(&content, chars as usize);
        row.insert("content_length".to_owned(), json!(length));
        row.insert("excerpt".to_owned(), json!(excerpt));
        row.insert("excerpt_truncated".to_owned(), json!(cut));
        row.insert("next_text_offset".to_owned(), json!(cut.then_some(chars)));
    }
    let next = has_more
        .then(|| rows.last().map(|row| row["message_index"].clone()))
        .flatten();
    Ok(json!({
        "session_reference": summary["reference"],
        "include_tools": options.include_tools,
        "results": rows,
        "has_more": has_more,
        "next_after_index": next,
    }))
}

fn message(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let (reference, index_from_ref) = session_reference_option(options)?;
    let index = match (options.index, index_from_ref) {
        (Some(index), _) | (None, Some(index)) => index,
        (None, None) => {
            return Err(QueryError::Usage(
                "message needs --index N or a --ref ending in #N".to_owned(),
            ));
        }
    };
    let summary = resolve_session(conn, &reference)?;
    let row_id = summary["row_id"].as_str().unwrap_or("");
    let chars = bounded("--chars", options.chars, 4000, 100, 20_000)?;
    let offset = bounded("--text-offset", options.text_offset, 0, 0, 100_000_000)?;
    let mut rows = select_rows(
        conn,
        "select reference, session_reference, message_index, author_type, raw_type,
           created_at_utc, model, token_total, content_truncated as source_content_truncated,
           length(coalesce(content_plain, '')) as content_length,
           substr(coalesce(content_plain, ''), ? + 1, ?) as excerpt
         from history_messages where session_row_id = ? and message_index = ?",
        &[
            SqlValue::Integer(offset),
            SqlValue::Integer(chars),
            SqlValue::Text(row_id.to_owned()),
            SqlValue::Integer(index),
        ],
    )?;
    let Some(mut row) = rows.pop() else {
        return Err(QueryError::NotFound(format!(
            "{} has no message {index}",
            summary["reference"].as_str().unwrap_or(&reference)
        )));
    };
    let length = row["content_length"].as_i64().unwrap_or(0);
    let returned = row["excerpt"]
        .as_str()
        .map_or(0, |text| text.chars().count() as i64);
    let end = offset + returned;
    row.insert("text_offset".to_owned(), json!(offset));
    row.insert("excerpt_truncated".to_owned(), json!(end < length));
    row.insert(
        "next_text_offset".to_owned(),
        json!((end < length).then_some(end)),
    );
    row.insert(
        "last_parsed_utc".to_owned(),
        summary["last_parsed_utc"].clone(),
    );
    Ok(json!({"result": row}))
}

fn export(conn: &Connection, options: &Options) -> QueryResult<Value> {
    let (reference, _) = session_reference_option(options)?;
    let mut summary = resolve_session(conn, &reference)?;
    let row_id = summary
        .remove("row_id")
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let max = bounded("--max-messages", options.max_messages, 500, 1, 5000)?;
    let chars = bounded("--chars", options.chars, 8000, 100, 20_000)?;
    let budget = bounded(
        "--max-chars",
        options.max_chars,
        1_000_000,
        1000,
        10_000_000,
    )?;
    let after = bounded(
        "--after-index",
        options.after_index,
        -1,
        -1,
        i64::from(i32::MAX),
    )?;
    let format = options.export_format.as_deref().unwrap_or("json");
    if !matches!(format, "json" | "markdown") {
        return Err(QueryError::Usage(format!(
            "--export-format must be json or markdown, not {format:?}"
        )));
    }
    let tools = if options.include_tools {
        ""
    } else {
        "and author_type in ('user', 'assistant')"
    };
    let candidates = select_rows(
        conn,
        &format!(
            "select reference, message_index, author_type, raw_type, created_at_utc, model,
               substr(coalesce(content_plain, ''), 1, ?) as content_plain,
               length(coalesce(content_plain, '')) as content_length,
               content_truncated as source_content_truncated, token_total
             from history_messages
             where session_row_id = ? and message_index > ? {tools}
             order by message_index limit ?"
        ),
        &[
            SqlValue::Integer(chars),
            SqlValue::Text(row_id),
            SqlValue::Integer(after),
            SqlValue::Integer(max + 1),
        ],
    )?;
    let mut rows = Vec::new();
    let mut used = 0i64;
    let mut truncated = false;
    for mut row in candidates {
        if rows.len() as i64 == max {
            truncated = true;
            break;
        }
        let returned = row["content_plain"]
            .as_str()
            .map_or(0, |text| text.chars().count() as i64);
        // Always return at least one message so a page always advances.
        if !rows.is_empty() && used + returned > budget {
            truncated = true;
            break;
        }
        used += returned;
        let length = row["content_length"].as_i64().unwrap_or(0);
        row.insert(
            "content_truncated_by_export".to_owned(),
            json!(returned < length),
        );
        rows.push(row);
    }
    let next = truncated
        .then(|| rows.last().map(|row| row["message_index"].clone()))
        .flatten();
    let mut payload = json!({
        "session": summary,
        "include_tools": options.include_tools,
        "export_format": format,
        "chars_per_message": chars,
        "truncated": truncated,
        "next_after_index": next,
    });
    if format == "json" {
        payload["messages"] = json!(rows);
    } else {
        payload["markdown"] = json!(markdown(&payload["session"], &rows, truncated));
    }
    Ok(payload)
}

fn markdown(session: &Value, rows: &[Map<String, Value>], truncated: bool) -> String {
    let text = |key: &str| session[key].as_str().unwrap_or("").to_owned();
    let title = [text("title"), text("thread_name"), text("session_key")]
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default();
    let mut out = format!("# {title}\n\n");
    for (label, key) in [
        ("Reference", "reference"),
        ("Project", "project"),
        ("Harness", "harness"),
        ("Working directory", "working_directory"),
        ("Started", "started_at_utc"),
        ("Last message", "last_message_at_utc"),
    ] {
        let value = text(key);
        if !value.is_empty() {
            out.push_str(&format!("- {label}: {value}\n"));
        }
    }
    out.push_str("\n## Conversation\n");
    for row in rows {
        let author = row["author_type"].as_str().unwrap_or("unknown");
        let time = row["created_at_utc"].as_str().unwrap_or("");
        let index = row["message_index"].as_i64().unwrap_or(0);
        out.push_str(&format!("\n### {index}. {author} {time}\n\n"));
        out.push_str(row["content_plain"].as_str().unwrap_or(""));
        out.push('\n');
    }
    if truncated {
        let last = rows
            .last()
            .and_then(|row| row["message_index"].as_i64())
            .unwrap_or(-1);
        out.push_str(&format!(
            "\n_Export truncated; continue with export --after-index {last}._\n"
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Text output

fn render_text(value: &Value) -> String {
    let mut out = String::new();
    let str_of = |row: &Value, key: &str| row[key].as_str().unwrap_or("").to_owned();
    match value["command"].as_str().unwrap_or("") {
        "search" | "sessions" | "messages" | "projects" => {
            for row in value["results"].as_array().into_iter().flatten() {
                let head = if row.get("reference").is_some() {
                    format!(
                        "{}  {}  {}",
                        str_of(row, "reference"),
                        str_of(row, "author_type"),
                        row["created_at_utc"]
                            .as_str()
                            .or_else(|| row["last_message_at_utc"].as_str())
                            .unwrap_or("")
                    )
                } else {
                    format!("{}  ({} sessions)", str_of(row, "project"), row["sessions"])
                };
                out.push_str(head.trim_end());
                out.push('\n');
                for key in ["title", "excerpt"] {
                    let text = str_of(row, key);
                    if !text.is_empty() {
                        out.push_str("  ");
                        out.push_str(&text.replace('\n', "\n  "));
                        out.push('\n');
                    }
                }
            }
            if value["has_more"] == json!(true) {
                if let Some(cursor) = value["next_cursor"].as_str() {
                    out.push_str(&format!("-- more: --cursor {cursor}\n"));
                } else if let Some(index) = value["next_after_index"].as_i64() {
                    out.push_str(&format!("-- more: --after-index {index}\n"));
                }
            }
            if out.is_empty() {
                out.push_str("No matches.\n");
            }
        }
        "message" => {
            let row = &value["result"];
            out.push_str(&format!(
                "{}  {}  {}\n{}\n",
                str_of(row, "reference"),
                str_of(row, "author_type"),
                str_of(row, "created_at_utc"),
                str_of(row, "excerpt")
            ));
            if let Some(next) = row["next_text_offset"].as_i64() {
                out.push_str(&format!("-- more: --text-offset {next}\n"));
            }
        }
        "export" if value["markdown"].is_string() => {
            out.push_str(value["markdown"].as_str().unwrap_or(""));
        }
        _ => {
            out = serde_json::to_string_pretty(value).unwrap_or_default();
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A standalone database in the OS temp folder, removed on drop.
    struct TempDatabase {
        dir: PathBuf,
        path: PathBuf,
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn temp_database(name: &str) -> TempDatabase {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "csv-query-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.sqlite");
        drop(crate::store::Store::open(&path, crate::store::OwnerMode::Standalone).unwrap());
        TempDatabase { dir, path }
    }

    /// Sessions in two projects, a sibling folder, two harnesses and two
    /// machines. "needle" messages share timestamps across sessions, some
    /// lack one, and some are tool output, so ties and nulls reach the
    /// keyset order.
    fn search_fixture() -> TempDatabase {
        let db = temp_database("search");
        crate::store::connection::ensure().unwrap();
        let conn = Connection::open(&db.path).unwrap();
        let sessions = [
            ("s-a", "codex", "m1", "Alpha", "F:\\p\\alpha"),
            ("s-b", "claude", "m1", "Alpha", "F:\\p\\alpha\\sub"),
            ("s-c", "codex", "m2", "Beta", "F:\\p\\beta"),
            ("s-d", "codex", "m1", "Alpha-old", "F:\\p\\alpha-old"),
            ("s-e", "claude", "m2", "alpha", "/mnt/f/p/alpha"),
        ];
        let mut count = 0;
        for (number, (id, harness, machine, project, directory)) in sessions.iter().enumerate() {
            conn.execute(
                "insert into sessions (id, session_id, harness, machine_id, project_name_snapshot,
                   working_directory_display, working_directory_platform, source_type,
                   source_file_path, display_path, platform_path, title, message_count,
                   last_message_at_utc, created_at_utc, updated_at_utc)
                 values (?1, ?1, ?2, ?3, ?4, ?5, ?5, 'windows', ?6, ?6, ?6, ?7, 12,
                   '2026-09-10T10:00:00Z', '2026-09-01T00:00:00Z', '2026-09-01T00:00:00Z')",
                rusqlite::params![
                    id,
                    harness,
                    machine,
                    project,
                    directory,
                    format!("C:\\src\\{id}.jsonl"),
                    format!("Session {id}"),
                ],
            )
            .unwrap();
            for index in 0..12 {
                let author = ["user", "assistant", "tool"][index % 3];
                let at = match index % 4 {
                    0 => None,
                    _ => Some(format!("2026-09-{:02}T10:00:00Z", 1 + (index / 2))),
                };
                let text = if (index + number) % 5 == 4 {
                    format!("unrelated text {index}")
                } else {
                    format!("the needle number {index} in {id}")
                };
                count += 1;
                conn.execute(
                    "insert into messages (id, session_id, message_index, author_type, created_at_utc,
                       content_plain, created_at_db_utc, updated_at_db_utc)
                     values (?, ?, ?, ?, ?, ?, '2026-09-01', '2026-09-01')",
                    rusqlite::params![count * 7, id, index as i64, author, at, text],
                )
                .unwrap();
            }
        }
        db
    }

    fn options(args: &[&str]) -> Options {
        parse_options(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    /// Every page of a search under one plan, following its cursors.
    fn all_pages(conn: &Connection, args: &[&str], plan: &SearchPlan) -> Vec<Value> {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut all = args.to_vec();
            if let Some(cursor) = &cursor {
                all.extend(["--cursor", cursor.as_str()]);
            }
            let options = options(&all);
            let request = SearchRequest::new(&options).unwrap();
            let page = search_with_plan(conn, &options, &request, plan.clone()).unwrap();
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            pages.push(page);
            if cursor.is_none() {
                return pages;
            }
        }
    }

    /// The matching references in keyset order, from a direct query over the
    /// history views (the definition the plans must reproduce).
    fn expected_references(conn: &Connection, args: &[&str]) -> Vec<String> {
        let options = options(args);
        let request = SearchRequest::new(&options).unwrap();
        let mut clauses = vec!["message_search match ?".to_owned()];
        let mut values = vec![SqlValue::Text(request.fts.clone())];
        if !options.include_tools {
            clauses.push("m.author_type in ('user', 'assistant')".to_owned());
        }
        clauses.extend(request.filters.clauses.iter().cloned());
        values.extend(request.filters.values.iter().cloned());
        select_rows(
            conn,
            &format!(
                "select m.reference from message_search
                 join history_messages m on m.message_rowid = message_search.rowid
                 join history_sessions h on h.row_id = m.session_row_id
                 where {}
                 order by coalesce(m.created_at_utc, '') desc, m.harness, m.machine_id,
                   m.session_key, m.message_index",
                clauses.join(" and ")
            ),
            &values,
        )
        .unwrap()
        .into_iter()
        .map(|row| row["reference"].as_str().unwrap().to_owned())
        .collect()
    }

    #[test]
    fn every_search_plan_returns_the_same_pages_and_cursors() {
        let db = search_fixture();
        let conn = open_read_only(&db.path).unwrap();
        let cases: [&[&str]; 7] = [
            &["--query", "needle", "--project", "alpha", "--limit", "3"],
            &["--query", "needle", "--path", "F:/p/alpha", "--limit", "4"],
            &[
                "--query",
                "needle",
                "--harness",
                "claude",
                "--include-tools",
                "--limit",
                "5",
            ],
            &[
                "--query",
                "needle",
                "--machine",
                "m2",
                "--since",
                "2026-09-03",
                "--limit",
                "2",
            ],
            &[
                "--query",
                "needle",
                "--project",
                "Alpha",
                "--until",
                "2026-09-04",
                "--limit",
                "3",
            ],
            &[
                "--query",
                "needle number",
                "--project",
                "Beta",
                "--harness",
                "codex",
                "--limit",
                "1",
            ],
            &["--query", "absent", "--project", "Alpha", "--limit", "3"],
        ];
        for args in cases {
            let options = options(args);
            let request = SearchRequest::new(&options).unwrap();
            let (ids, _, _) = candidate_sessions(&conn, &request.filters).unwrap();
            let reference = all_pages(&conn, args, &SearchPlan::Hits);
            for plan in [
                SearchPlan::HitsInSessions(ids.clone()),
                SearchPlan::Sessions(ids),
            ] {
                assert_eq!(
                    all_pages(&conn, args, &plan),
                    reference,
                    "{args:?} {plan:?}"
                );
            }
            let returned: Vec<String> = reference
                .iter()
                .flat_map(|page| page["results"].as_array().unwrap().clone())
                .map(|row| row["reference"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(returned, expected_references(&conn, args), "{args:?}");
            for row in reference
                .iter()
                .flat_map(|page| page["results"].as_array().unwrap())
            {
                assert!(
                    row["excerpt"].as_str().unwrap().contains("[needle]") || args[1] == "absent"
                );
                assert!(row["content_length"].as_i64().unwrap() > 0);
            }
        }
        // The fixture really pages, ties and all.
        let pages = all_pages(&conn, cases[0], &SearchPlan::Hits);
        assert!(pages.len() > 2);
    }

    #[test]
    fn plan_choice_matches_measured_workloads() {
        // (hits, sessions, messages) measured on a 2.3M-message database.
        // A selective project: starting from its sessions was 2.5x faster.
        assert_eq!(plan_kind(107_753, 304, 20_466), PlanKind::Sessions);
        assert_eq!(plan_kind(107_753, 403, 39_565), PlanKind::Sessions);
        // A large project with few sessions per message: still faster.
        assert_eq!(plan_kind(107_753, 1_541, 610_603), PlanKind::Sessions);
        // 61k small sessions: one index seek each loses to the hit list.
        assert_eq!(plan_kind(120_831, 60_982, 334_468), PlanKind::Hits);
        // A filter matching every session (both harnesses).
        assert_eq!(plan_kind(107_753, 78_776, 2_275_269), PlanKind::Hits);
        // Large sessions, but few of them: filter the hits by session ID.
        assert_eq!(plan_kind(107_753, 5_000, 900_000), PlanKind::HitsInSessions);
    }

    /// `EXPLAIN QUERY PLAN` lines below the node whose detail starts with
    /// `parent`.
    fn plan_lines_under(
        conn: &Connection,
        sql: &str,
        values: &[SqlValue],
        parent: &str,
    ) -> Vec<String> {
        let mut statement = conn.prepare(&format!("explain query plan {sql}")).unwrap();
        let rows: Vec<(i64, i64, String)> = statement
            .query_map(params_from_iter(values.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let root = rows
            .iter()
            .find(|(_, _, detail)| detail.starts_with(parent))
            .unwrap_or_else(|| panic!("no {parent} in {rows:?}"))
            .0;
        let mut ids = vec![root];
        let mut lines = Vec::new();
        for (id, parent_id, detail) in &rows {
            if ids.contains(parent_id) {
                ids.push(*id);
                lines.push(detail.clone());
            }
        }
        lines
    }

    #[test]
    fn search_pages_on_narrow_columns_and_looks_up_each_session_once() {
        let db = search_fixture();
        let conn = open_read_only(&db.path).unwrap();
        let options = options(&["--query", "needle", "--project", "Alpha"]);
        let request = SearchRequest::new(&options).unwrap();
        let (ids, _, _) = candidate_sessions(&conn, &request.filters).unwrap();
        for plan in [
            SearchPlan::Hits,
            SearchPlan::HitsInSessions(ids.clone()),
            SearchPlan::Sessions(ids),
        ] {
            let (sql, values) = search_sql(&request, &options, plan.clone()).unwrap();
            let page = plan_lines_under(&conn, &sql, &values, "MATERIALIZE page");
            let session_lookups = page
                .iter()
                .filter(|line| line.starts_with("SEARCH s "))
                .count();
            assert_eq!(session_lookups, 1, "{plan:?}: {page:?}");
            if matches!(plan, SearchPlan::Sessions(_)) {
                assert!(
                    page.iter()
                        .any(|line| line.starts_with("SEARCH m USING INDEX")),
                    "{page:?}"
                );
                assert!(
                    !page
                        .iter()
                        .any(|line| line == "SCAN m" || line.starts_with("SCAN m ")),
                    "{page:?}"
                );
            } else {
                assert!(
                    page.iter().any(|line| line.contains("SCAN message_search")),
                    "{page:?}"
                );
            }
            // The snippet's full-text lookup belongs to the final page only.
            let snippet = plan_lines_under(&conn, &sql, &values, "CORRELATED SCALAR SUBQUERY");
            assert!(
                snippet.iter().any(|line| line.contains("message_search")),
                "{snippet:?}"
            );
            assert!(
                !page.iter().any(|line| line.contains("CORRELATED")),
                "{page:?}"
            );
        }
    }

    #[test]
    fn search_index_readiness_distinguishes_fresh_complete_and_running_backfill() {
        let state = |pairs: &[(&str, &str)]| {
            let map: Map<String, Value> = pairs
                .iter()
                .map(|(key, value)| (format!("message_search.backfill.{key}"), json!(value)))
                .collect();
            message_search_index(&map)
        };
        // A database created empty: migration 012 found no messages.
        let fresh = state(&[
            ("last_message_rowid", "0"),
            ("target_message_rowid", "0"),
            ("target_message_count", "-1"),
            ("indexed_message_count", "0"),
        ]);
        assert_eq!(fresh["ready"], true);
        assert_eq!(fresh["legacy_backfill"], "not_needed");
        let complete = state(&[
            ("last_message_rowid", "900"),
            ("target_message_rowid", "900"),
        ]);
        assert_eq!(complete["ready"], true);
        assert_eq!(complete["legacy_backfill"], "complete");
        let running = state(&[
            ("last_message_rowid", "300"),
            ("target_message_rowid", "900"),
        ]);
        assert_eq!(running["ready"], false);
        assert_eq!(running["legacy_backfill"], "in_progress");
        assert_eq!(running["backfilled_through_rowid"], 300);
        assert_eq!(running["target_rowid"], 900);
        assert_eq!(state(&[])["legacy_backfill"], "not_needed");
    }

    #[test]
    fn status_reports_a_fresh_database_as_searchable() {
        let db = search_fixture();
        let conn = open_read_only(&db.path).unwrap();
        let status = status(&conn).unwrap();
        assert_eq!(status["message_search_index"]["ready"], true);
        assert_eq!(
            status["message_search_index"]["legacy_backfill"],
            "not_needed"
        );
        // The raw counters stay as stored for existing readers.
        assert_eq!(
            status["message_search_backfill"]["message_search.backfill.target_message_count"],
            "-1"
        );
    }

    #[test]
    fn timeouts_have_their_own_error_code_and_hub_clients_outwait_the_hub() {
        let interrupted = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        );
        let error = QueryError::from(interrupted);
        assert_eq!(error.code(), "timeout");
        assert_eq!(error.exit_code(), 1);
        assert_eq!(error_json(&error)["code"], "timeout");
        assert!(HUB_QUERY_CLIENT_TIMEOUT >= QUERY_TIME_LIMIT + Duration::from_secs(15));
    }

    #[test]
    fn hub_errors_keep_the_query_error_class_and_message() {
        let error = hub_query_error(
            504,
            Some(&json!({"error": "The query took longer than 10 seconds", "code": "timeout"})),
        );
        assert!(matches!(error, QueryError::TimedOut(_)));
        assert_eq!(
            error.message(),
            "hub query failed (HTTP 504): The query took longer than 10 seconds"
        );
        assert!(matches!(
            hub_query_error(400, Some(&json!({"error": "bad", "code": "usage"}))),
            QueryError::Usage(_)
        ));
        // A hub without error codes is classified by status.
        assert!(matches!(
            hub_query_error(404, Some(&json!({"error": "query failed"}))),
            QueryError::NotFound(_)
        ));
        assert!(matches!(
            hub_query_error(504, None),
            QueryError::TimedOut(_)
        ));
        assert!(matches!(hub_query_error(502, None), QueryError::Failed(_)));
    }

    #[test]
    fn queries_are_literal_words() {
        assert_eq!(
            fts_query("shutdown queue").unwrap(),
            "\"shutdown\" AND \"queue\""
        );
        assert_eq!(
            fts_query("a\" OR b*").unwrap(),
            "\"a\" AND \"OR\" AND \"b\""
        );
        assert!(fts_query("  ").is_err());
        assert!(fts_query(&"w ".repeat(31)).is_err());
    }

    #[test]
    fn cursors_round_trip_and_reject_other_commands() {
        let cursor = encode_cursor("search", "scope", &[json!("2026"), json!(3)]);
        assert_eq!(
            decode_cursor("search", "scope", &cursor).unwrap(),
            vec![json!("2026"), json!(3)]
        );
        assert!(decode_cursor("sessions", "scope", &cursor).is_err());
        assert!(decode_cursor("search", "other", &cursor).is_err());
        assert!(decode_cursor("search", "scope", "zz").is_err());
    }

    #[test]
    fn instants_need_a_zone() {
        assert_eq!(
            parse_instant("--since", "2026-09-01").unwrap(),
            "2026-09-01T00:00:00.000Z"
        );
        assert_eq!(
            parse_instant("--since", "2026-09-01T10:00:00+02:00").unwrap(),
            "2026-09-01T08:00:00.000Z"
        );
        assert!(parse_instant("--since", "2026-09-01T10:00:00").is_err());
        assert!(parse_instant("--since", "yesterday").is_err());
    }

    #[test]
    fn message_references_split_at_a_numeric_suffix() {
        assert_eq!(
            split_message_reference("history://m/codex/s#12"),
            ("history://m/codex/s", Some(12))
        );
        assert_eq!(
            split_message_reference("history://m/codex/s"),
            ("history://m/codex/s", None)
        );
        assert_eq!(split_message_reference("a#b"), ("a#b", None));
    }
}
