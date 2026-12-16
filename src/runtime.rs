//! Port of packages/codemode/src/runtime.ts (codemode 0.5.9, 4d40001).
//!
//! CodemodeRuntime — durable execution engine, implemented as a DurableObject
//! facet of the agent.
//!
//! The Executor is a simple, stateless sandbox: it runs code once and dispatches
//! tool calls back. The Runtime wraps an executor and makes execution durable via
//! abort-and-replay:
//!
//!   - Every tool call AND every `codemode.step(name, fn)` is recorded in a
//!     durable log (the replay spine).
//!   - Reads / steps execute and their result is recorded.
//!   - Actions requiring approval are recorded as pending, and the run aborts.
//!   - On `continue`, the same code re-runs. Calls already in the log are served
//!     from it (noop — reads/steps return recorded results, applied
//!     actions return theirs). The newly-approved action executes for real, then
//!     the run proceeds to the next pause or completion.
//!
//! `codemode.step(name, fn)` is the explicit side-effect boundary: any
//! nondeterministic or side-effectful work wrapped in a step is recorded once
//! and replayed thereafter, so replay correctness does not depend on the code
//! being incidentally deterministic.
//!
//! ## Statelessness (concurrency + hibernation safety)
//!
//! The facet keeps **no per-run state in instance memory**. Every method that
//! participates in a run is addressed by an explicit `executionId` and, where
//! relevant, a `seq` allocated by the host (the proxy tool) — never an in-memory
//! cursor. This means:
//!
//!   - Two executions can run concurrently without clobbering each other (each
//!     run threads its own id + sequence; there is no shared "current cursor").
//!   - The facet may hibernate mid-run between tool calls without losing its
//!     place: the sequence lives on the host call stack and the log lives in
//!     durable storage.
//!
//! The only durable state is per-execution: the log, pending actions, result,
//! snippets. The executor and connector stubs are transient — the proxy tool
//! re-provides them on each message (they can't survive hibernation anyway).
//!
//! ## Storage layout
//!
//! The facet's own SQLite database (facets each get an isolated DB) holds three
//! tables: `cm_executions` (one row per execution: code, status, final result),
//! `cm_log` (one row per connector call / step — appends write one small row
//! instead of rewriting the whole execution), and `cm_snippets`. Args/results
//! are serialized with the storage codec (binary + bigint safe). Any single
//! serialized value is capped at `MAX_DURABLE_VALUE_BYTES`: a durable log can't
//! truncate values (replay would feed resumed code corrupted data), so an
//! oversized value fails the run with a clear, model-actionable error instead.
//!
//! Rust port: a SQLite database through rusqlite stands in for the facet's
//! Durable Object storage (one database per facet). `DurableObject` itself
//! isn't ported.

use std::cmp::Ordering;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::codec::{parse_for_storage, stringify_for_storage};
use crate::js::{json_stringify, utf16_len, utf16_prefix};

// ---------------------------------------------------------------------------
// Durable types
// ---------------------------------------------------------------------------

/// The state of one durable log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolLogEntryState {
    /// decided to execute; result not yet recorded (crash window)
    Executing,
    /// executed for real, result recorded
    Applied,
    /// awaiting approval — the run aborted here
    Pending,
    /// rolled back
    Reverted,
    /// failed the run (e.g. unrecordable result); side effects may have run
    Error,
}

/// Connector name used for `codemode.step(name, fn)` log entries.
pub const STEP_CONNECTOR: &str = "__step";

// Rust port: `None` is `undefined`, a property that JSON leaves out, so
// `args`, `result` and `ephemeral` are skipped when `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolLogEntry {
    pub seq: i64,
    pub connector: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    /// Recorded result for replay. Present once applied (never for ephemeral).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Whether this call required approval (vs. a read or step).
    pub requires_approval: bool,
    /// Ephemeral entries (`replay: "reexecute"` tools) re-execute on replay
    /// instead of replaying a recorded result; their result is never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
    pub state: ToolLogEntryState,
}

/// The status of an execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Running,
    Paused,
    Completed,
    Error,
    Rejected,
    RolledBack,
}

// Rust port: `None` is `undefined` and is left out of the JSON. The
// TypeScript builds `log` as a sparse array (`log[entry.seq] = entry`); a hole
// is `None` here, which serializes as `null`, as JSON prints a hole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionState {
    pub id: String,
    pub code: String,
    pub status: ExecutionStatus,
    pub log: Vec<Option<ToolLogEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<Vec<String>>,
    /// Connector names the execution was started with. Recorded so a later
    /// resume can verify the required connectors are still configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connectors: Option<Vec<String>>,
    /// Epoch ms the execution was created.
    pub created_at: i64,
    /// Epoch ms of the last state change.
    pub updated_at: i64,
}

// Rust port: `args` is left out of the JSON when `None` (`undefined`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingAction {
    pub execution_id: String,
    pub seq: i64,
    pub connector: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
}

/// The decision the runtime returns for a single tool call or step during a run.
///   - "replay": return `result` without executing
///   - "execute": execute, then report the result back via `recordResult`
///   - "pause": stop the run (the binding throws the pause sentinel)
// Rust port: `Replay`'s `result` is left out of the JSON when `None`
// (`undefined`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ToolDecision {
    Replay {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    Execute {
        seq: i64,
    },
    // "pause" tells the host to abort the sandbox run. The reason lives on the
    // execution: status "paused" (awaiting approval) or "error" (replay
    // divergence). Routing divergence through the execution record rather than a
    // thrown sandbox error keeps it out of the cross-worker rejection path.
    Pause {
        seq: i64,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BeginOptions {
    /// Terminal executions retained per runtime. Defaults to 50.
    pub max_executions: Option<i64>,
    /// Connector names configured on the runtime starting this execution.
    pub connectors: Option<Vec<String>>,
}

/// Default number of terminal executions to retain per runtime.
pub const DEFAULT_MAX_EXECUTIONS: i64 = 50;

/// Cap for any single serialized value stored in the durable log (args, a
/// recorded result, the final result), counted in UTF-16 code units. A Durable
/// Object's SQLite row holds 8 MiB in production but about 2.2 MB in older
/// local workerd and the vitest pool (measured). ASCII values under the cap fit
/// every runtime; a value of 3-byte characters can reach 3 MB of UTF-8, which
/// fits production only. Truncating args or recorded results is never an
/// option (replay would feed resumed code corrupted data), so a breach fails
/// the run with a model-actionable error. A final result over the cap is
/// replaced by a note, since replay never needs it (see `complete`).
pub const MAX_DURABLE_VALUE_BYTES: usize = 1_000_000;

/// Default age after which a paused (awaiting-approval) run can be expired.
pub const DEFAULT_PAUSED_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Model-actionable error for a value too large to record durably.
pub fn too_large_message(what: &str, size: usize) -> String {
    format!(
        "{what} is too large to record durably ({size} bytes > \
         {MAX_DURABLE_VALUE_BYTES} byte limit). Write large data to a file or \
         workspace instead and pass/return a small reference (such as a path)."
    )
}

// ---------------------------------------------------------------------------
// Stable serialization for replay-divergence comparison of args.
// ---------------------------------------------------------------------------

/// Deterministic JSON of a value: object keys sorted recursively, BigInt tagged.
/// Used to compare a replayed call's args against the recorded args. Best-effort
/// — returns `undefined` if the value can't be serialized (e.g. a cycle), in
/// which case the caller skips the args check rather than reporting a false
/// divergence.
// Rust port: `undefined` is `None`, in and out. The `bigint` branch has no
// trigger: a BigInt is the codec's envelope object by the time it is a
// `Value`, so it is sorted like any object. The `catch` that returns
// `undefined` (a cycle) can't happen with a `Value`.
pub fn stable_stringify(value: Option<&Value>) -> Option<String> {
    value.map(|v| json_stringify(&sorted(v)))
}

/// The value with every object rebuilt as the replacer does:
/// `Object.keys(record).sort()` order, then integer-like keys first.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            // The default sort compares UTF-16 code units.
            keys.sort_by(|a, b| cmp_utf16(a, b));
            // A rebuilt object still enumerates canonical array indices first,
            // in ascending numeric order, then the other keys in insertion
            // order.
            let (mut indices, others): (Vec<&String>, Vec<&String>) =
                keys.into_iter().partition(|k| array_index(k).is_some());
            indices.sort_by_key(|k| array_index(k));
            let mut out = Map::new();
            for key in indices.into_iter().chain(others) {
                out.insert(key.clone(), sorted(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Compares two strings by UTF-16 code units, as JavaScript's default sort does.
fn cmp_utf16(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The value of a canonical array index: no leading zero, below 2^32 - 1.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

// ---------------------------------------------------------------------------
// Row shapes
// ---------------------------------------------------------------------------

/// A `cm_executions` row, read by column name.
struct ExecutionRow {
    id: String,
    code: String,
    status: String,
    result: Option<String>,
    error: Option<String>,
    logs: Option<String>,
    connectors: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl ExecutionRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            code: row.get("code")?,
            status: row.get("status")?,
            result: row.get("result")?,
            error: row.get("error")?,
            logs: row.get("logs")?,
            connectors: row.get("connectors")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }
}

/// A `cm_log` row, read by column name.
struct LogRow {
    seq: i64,
    connector: String,
    method: String,
    args: Option<String>,
    result: Option<String>,
    requires_approval: i64,
    ephemeral: i64,
    state: String,
}

impl LogRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get("seq")?,
            connector: row.get("connector")?,
            method: row.get("method")?,
            args: row.get("args")?,
            result: row.get("result")?,
            requires_approval: row.get("requires_approval")?,
            ephemeral: row.get("ephemeral")?,
            state: row.get("state")?,
        })
    }
}

// Rust port: the TypeScript casts the column text (`row.state as
// ToolLogEntryState`); a Rust enum has to parse it, so an unknown value is an
// error.
fn parse_lowercase_enum<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_json::from_value(Value::String(text.to_string())).map_err(|err| err.to_string())
}

fn row_to_entry(row: LogRow) -> Result<ToolLogEntry, String> {
    Ok(ToolLogEntry {
        seq: row.seq,
        connector: row.connector,
        method: row.method,
        args: parse_for_storage(row.args.as_deref())?,
        result: parse_for_storage(row.result.as_deref())?,
        requires_approval: row.requires_approval == 1,
        ephemeral: if row.ephemeral == 1 { Some(true) } else { None },
        state: parse_lowercase_enum(&row.state)?,
    })
}

/// Serialize a value for a durable column. `undefined` → SQL NULL; throws a
/// model-actionable error when the value is too large or not serializable
/// (e.g. cyclic) — the durable log can't store an approximation.
// Rust port: `Err` carries what the TypeScript throws. A `Value` can't hold a
// cycle, so the "not serializable" branch can't happen. Its message, word for
// word: `${what} could not be recorded durably (not serializable:
// ${err instanceof Error ? err.message : String(err)}). Only JSON-compatible
// values (plus binary and bigint) can cross a durable replay boundary.`
fn to_stored(what: &str, value: Option<&Value>) -> Result<Option<String>, String> {
    let Some(stored) = stringify_for_storage(value) else {
        return Ok(None);
    };
    let len = utf16_len(&stored);
    if len > MAX_DURABLE_VALUE_BYTES {
        return Err(too_large_message(what, len));
    }
    Ok(Some(stored))
}

// ---------------------------------------------------------------------------
// CodemodeRuntime facet
// ---------------------------------------------------------------------------

// Rust port: the facet's storage is one SQLite connection through rusqlite
// (`ctx.storage.sql`), behind a mutex because `Connection` is `Send` but not
// `Sync`. `DurableObject` and its `env` aren't ported, so the constructors
// take a database path (or none) instead of a `DurableObjectState`. Each
// method takes the lock once and holds it for its whole body, as a Durable
// Object's synchronous method runs without interleaving; the methods are
// `async` to keep the RPC surface, but never `.await`.
pub struct CodemodeRuntime {
    conn: Mutex<Connection>,
}

/// `Date.now()`.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl CodemodeRuntime {
    /// Opens (creating if needed) the SQLite database at `path`, one per facet.
    // Rust port: stands in for the Durable Object constructor. `journal_mode`
    // is WAL because two ptc processes may share one file.
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|err| err.to_string())?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|err| err.to_string())?;
        Self::with_connection(conn)
    }

    /// An in-memory database, for tests.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|err| err.to_string())?;
        Self::with_connection(conn)
    }

    fn with_connection(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "
        CREATE TABLE IF NOT EXISTS cm_executions (
          id TEXT PRIMARY KEY,
          code TEXT NOT NULL,
          status TEXT NOT NULL,
          result TEXT,
          error TEXT,
          logs TEXT,
          connectors TEXT,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS cm_executions_status
          ON cm_executions (status, created_at);
        CREATE TABLE IF NOT EXISTS cm_log (
          execution_id TEXT NOT NULL,
          seq INTEGER NOT NULL,
          connector TEXT NOT NULL,
          method TEXT NOT NULL,
          args TEXT,
          result TEXT,
          requires_approval INTEGER NOT NULL DEFAULT 0,
          ephemeral INTEGER NOT NULL DEFAULT 0,
          state TEXT NOT NULL,
          PRIMARY KEY (execution_id, seq)
        );
        CREATE TABLE IF NOT EXISTS cm_snippets (
          name TEXT PRIMARY KEY,
          description TEXT NOT NULL,
          code TEXT NOT NULL,
          saved_at INTEGER NOT NULL,
          input_schema TEXT,
          connectors TEXT
        );
      ",
        )
        .map_err(|err| err.to_string())?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// The connection, locked. A poisoned lock is recovered: a panic in
    /// another method can't leave a half-written statement behind.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // -----------------------------------------------------------------------
    // Run lifecycle
    //
    // Every method targets an explicit `executionId`. There is deliberately no
    // "current execution" pointer: it would be a single shared slot that the
    // most recent run wins, which is racy the moment two runs are in flight.
    // The host (proxy tool) holds the id for the run it is driving, and approval
    // UIs get ids from `listPending()` / `listExecutions()`.
    // -----------------------------------------------------------------------

    /// Begin a fresh execution. Returns the execution id. Prunes old terminal
    /// executions down to `maxExecutions` (newest kept). The connector names the
    /// runtime was created with are recorded on the execution so a later resume
    /// can verify they are still configured.
    // Rust port: the insert and the prune run in one transaction. A Durable
    // Object coalesces a synchronous method's writes into one implicit
    // transaction; SQLite needs it said. The id's uuid is a v4 built from
    // SQLite's `randomblob(16)`, in place of `crypto.randomUUID()`.
    pub async fn begin(&self, code: &str, options: Option<BeginOptions>) -> Result<String, String> {
        let code_len = utf16_len(code);
        if code_len > MAX_DURABLE_VALUE_BYTES {
            return Err(too_large_message("The execution code", code_len));
        }
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let now = now_ms();
        let id = format!("exec_{now:016}_{}", random_uuid(&tx)?);
        let connectors = options
            .as_ref()
            .and_then(|o| o.connectors.as_ref())
            .map(|names| {
                json_stringify(&Value::Array(
                    names.iter().map(|n| Value::String(n.clone())).collect(),
                ))
            });
        tx.execute(
            "INSERT INTO cm_executions
        (id, code, status, connectors, created_at, updated_at)
        VALUES (?, ?, 'running', ?, ?, ?)",
            params![id, code, connectors, now, now],
        )
        .map_err(|err| err.to_string())?;
        let max = options
            .as_ref()
            .and_then(|o| o.max_executions)
            .unwrap_or(DEFAULT_MAX_EXECUTIONS);
        prune_terminal(&tx, max, Some(&id))?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(id)
    }

    /// Resume an execution for a replay run. Only a `paused` run can be resumed:
    /// reviving a terminal run (completed/error/rejected/rolled_back) would
    /// re-offer a rejected action for approval or re-apply rolled-back side
    /// effects, and restarting an already-`running` run would race. Returns `None`
    /// (no state change) when the run is missing or not paused — the caller turns
    /// that into a clear error.
    pub async fn resume(&self, id: &str) -> Result<Option<ExecutionState>, String> {
        let conn = self.lock();
        match execution_row(&conn, id)? {
            Some(row) if row.status == "paused" => {}
            _ => return Ok(None),
        }
        conn.execute(
            "UPDATE cm_executions SET status = 'running', updated_at = ? WHERE id = ?",
            params![now_ms(), id],
        )
        .map_err(|err| err.to_string())?;
        get(&conn, id)
    }

    /// Mark the run completed with a final result. Replay never needs the final
    /// result (a resume re-derives it), so an oversized/unserializable result is
    /// replaced with a placeholder note in the audit trail rather than failing a
    /// run that genuinely completed.
    pub async fn complete(
        &self,
        execution_id: &str,
        result: Option<&Value>,
        logs: Option<&[String]>,
    ) -> Result<(), String> {
        let conn = self.lock();
        require_row(&conn, execution_id)?;
        let stored_result = match to_stored("The final result", result) {
            Ok(stored) => stored,
            Err(message) => stringify_for_storage(Some(&Value::String(format!(
                "[codemode: result omitted from the audit trail — {message}]"
            )))),
        };
        conn.execute(
            "UPDATE cm_executions
        SET status = 'completed', result = ?, logs = ?, updated_at = ?
        WHERE id = ?",
            params![stored_result, stored_logs(logs), now_ms(), execution_id],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Mark the run errored.
    pub async fn fail(
        &self,
        execution_id: &str,
        error: &str,
        logs: Option<&[String]>,
    ) -> Result<(), String> {
        let conn = self.lock();
        require_row(&conn, execution_id)?;
        conn.execute(
            "UPDATE cm_executions
        SET status = 'error', error = ?, logs = ?, updated_at = ?
        WHERE id = ?",
            params![
                utf16_prefix(error, MAX_DURABLE_VALUE_BYTES),
                stored_logs(logs),
                now_ms(),
                execution_id
            ],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Inspection + retention
    // -----------------------------------------------------------------------

    pub async fn get_execution(&self, id: &str) -> Result<Option<ExecutionState>, String> {
        let conn = self.lock();
        get(&conn, id)
    }

    /// List executions, newest first. Optionally cap the number returned.
    pub async fn list_executions(&self, limit: Option<i64>) -> Result<Vec<ExecutionState>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT * FROM cm_executions ORDER BY created_at DESC, id DESC
          LIMIT ?",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![limit.unwrap_or(-1)], ExecutionRow::from_row)
            .map_err(|err| err.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| err.to_string())?;
        rows.into_iter().map(|row| assemble(&conn, row)).collect()
    }

    /// Delete one execution. Returns whether it existed.
    // Rust port: the two deletes run in one transaction (see `begin`).
    pub async fn delete_execution(&self, id: &str) -> Result<bool, String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let existed = execution_row(&tx, id)?.is_some();
        tx.execute("DELETE FROM cm_log WHERE execution_id = ?", params![id])
            .map_err(|err| err.to_string())?;
        tx.execute("DELETE FROM cm_executions WHERE id = ?", params![id])
            .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(existed)
    }

    /// Delete terminal (completed/error) executions, keeping the newest `keep`.
    /// Running/paused executions are never deleted. Returns the count removed.
    // Rust port: `keep` defaults to `DEFAULT_MAX_EXECUTIONS` when `None`, and
    // the deletes run in one transaction (see `begin`).
    pub async fn prune_executions(&self, keep: Option<i64>) -> Result<usize, String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let removed = prune_terminal(&tx, keep.unwrap_or(DEFAULT_MAX_EXECUTIONS), None)?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(removed)
    }
}

// Rust port: the class's private `#` methods are free functions that take the
// open connection, so a method that already holds the lock doesn't lock again.

/// `crypto.randomUUID()`: a lowercase hyphenated v4 UUID from SQLite's
/// `randomblob(16)`.
fn random_uuid(conn: &Connection) -> Result<String, String> {
    let mut bytes: Vec<u8> = conn
        .query_row("SELECT randomblob(16)", [], |row| row.get(0))
        .map_err(|err| err.to_string())?;
    if bytes.len() != 16 {
        return Err("randomblob(16) did not return 16 bytes".to_string());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn prune_terminal(conn: &Connection, keep: i64, protect_id: Option<&str>) -> Result<usize, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id FROM cm_executions
          WHERE status IN ('completed', 'error', 'rejected', 'rolled_back')
            AND id != ?
          ORDER BY created_at DESC, id DESC",
        )
        .map_err(|err| err.to_string())?;
    let ids = stmt
        .query_map(params![protect_id.unwrap_or("")], |row| {
            row.get::<_, String>("id")
        })
        .map_err(|err| err.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())?;
    // `rows.length <= keep`, then `rows.slice(keep)`: a negative `keep` counts
    // from the end, so it takes the last `|keep|` rows, and it is never `>=`
    // the length.
    let len = ids.len() as i64;
    if len <= keep {
        return Ok(0);
    }
    let start = if keep < 0 { (len + keep).max(0) } else { keep } as usize;
    let to_delete = &ids[start..];
    for id in to_delete {
        conn.execute("DELETE FROM cm_log WHERE execution_id = ?", params![id])
            .map_err(|err| err.to_string())?;
        conn.execute("DELETE FROM cm_executions WHERE id = ?", params![id])
            .map_err(|err| err.to_string())?;
    }
    Ok(to_delete.len())
}

/// Serialize console logs; an oversized log array is truncated with a note.
fn stored_logs(logs: Option<&[String]>) -> Option<String> {
    let logs = logs.filter(|l| !l.is_empty())?;
    let to_json = |entries: &[String]| {
        json_stringify(&Value::Array(
            entries.iter().map(|e| Value::String(e.clone())).collect(),
        ))
    };
    let mut stored = to_json(logs);
    let mut entries: Vec<String> = logs.to_vec();
    while utf16_len(&stored) > MAX_DURABLE_VALUE_BYTES && !entries.is_empty() {
        let mut next =
            vec!["[codemode: earlier console output dropped — too large to record]".to_string()];
        next.extend_from_slice(&entries[entries.len().div_ceil(2)..]);
        // Rust port: the TypeScript loops for ever when a round leaves
        // `entries` unchanged: with two or more entries whose last one alone is
        // over the cap, `["x", huge]` becomes `[note, huge]` and then
        // `[note, huge]` again. Here the loop stops when a round changes
        // nothing, and the check below then gives NULL.
        if next == entries {
            break;
        }
        entries = next;
        stored = to_json(&entries);
    }
    (utf16_len(&stored) <= MAX_DURABLE_VALUE_BYTES).then_some(stored)
}

fn execution_row(conn: &Connection, id: &str) -> Result<Option<ExecutionRow>, String> {
    conn.query_row(
        "SELECT * FROM cm_executions WHERE id = ?",
        params![id],
        ExecutionRow::from_row,
    )
    .optional()
    .map_err(|err| err.to_string())
}

fn require_row(conn: &Connection, id: &str) -> Result<ExecutionRow, String> {
    execution_row(conn, id)?.ok_or_else(|| format!("No execution \"{id}\""))
}

fn assemble(conn: &Connection, row: ExecutionRow) -> Result<ExecutionState, String> {
    let mut stmt = conn
        .prepare("SELECT * FROM cm_log WHERE execution_id = ? ORDER BY seq")
        .map_err(|err| err.to_string())?;
    let log_rows = stmt
        .query_map(params![row.id], LogRow::from_row)
        .map_err(|err| err.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())?;
    // Rust port: the TypeScript's sparse array (`log[entry.seq] = entry`),
    // with `None` for each hole.
    let mut log: Vec<Option<ToolLogEntry>> = Vec::new();
    for entry in log_rows.into_iter().map(row_to_entry) {
        let entry = entry?;
        let Ok(index) = usize::try_from(entry.seq) else {
            continue;
        };
        if log.len() <= index {
            log.resize(index + 1, None);
        }
        log[index] = Some(entry);
    }
    Ok(ExecutionState {
        id: row.id,
        code: row.code,
        status: parse_lowercase_enum(&row.status)?,
        log,
        result: parse_for_storage(row.result.as_deref())?,
        error: row.error,
        logs: parse_string_list(row.logs.as_deref())?,
        connectors: parse_string_list(row.connectors.as_deref())?,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

/// `row.logs ? (JSON.parse(row.logs) as string[]) : undefined`.
fn parse_string_list(text: Option<&str>) -> Result<Option<Vec<String>>, String> {
    match text {
        Some(text) if !text.is_empty() => serde_json::from_str(text)
            .map(Some)
            .map_err(|err| err.to_string()),
        _ => Ok(None),
    }
}

fn get(conn: &Connection, id: &str) -> Result<Option<ExecutionState>, String> {
    execution_row(conn, id)?
        .map(|row| assemble(conn, row))
        .transpose()
}

// Rust port: extra tests (not in runtime.test.ts)
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    mod too_large_message {
        use super::*;

        #[test]
        fn has_the_exact_text() {
            assert_eq!(
                too_large_message("The execution code", 1_000_001),
                "The execution code is too large to record durably (1000001 bytes > \
                 1000000 byte limit). Write large data to a file or workspace instead \
                 and pass/return a small reference (such as a path)."
            );
        }
    }

    mod stable_stringify {
        use super::*;

        fn s(value: Value) -> Option<String> {
            stable_stringify(Some(&value))
        }

        #[test]
        fn none_is_none() {
            assert_eq!(stable_stringify(None), None);
        }

        #[test]
        fn null_is_null() {
            assert_eq!(s(json!(null)), Some("null".to_string()));
        }

        #[test]
        fn sorts_nested_objects_and_keeps_array_order() {
            assert_eq!(
                s(json!({"b": [3, {"z": 1, "a": 2}, 1], "a": {"y": null, "x": true}})),
                Some(r#"{"a":{"x":true,"y":null},"b":[3,{"a":2,"z":1},1]}"#.to_string())
            );
        }

        #[test]
        fn lists_integer_like_keys_first_in_numeric_order() {
            assert_eq!(
                s(json!({"b": 1, "10": 2, "9": 3, "a": 4})),
                Some(r#"{"9":3,"10":2,"a":4,"b":1}"#.to_string())
            );
            // Not canonical array indices: leading zero, sign, and 2^32 - 1.
            assert_eq!(
                s(json!({"b": 1, "01": 2, "-1": 3, "4294967295": 4, "4294967294": 5})),
                Some(r#"{"4294967294":5,"-1":3,"01":2,"4294967295":4,"b":1}"#.to_string())
            );
        }

        #[test]
        fn sorts_by_utf16_code_units() {
            // U+1F600 is the surrogate pair D83D DE00, which sorts before U+FF61.
            assert_eq!(
                s(json!({"\u{ff61}": 1, "\u{1f600}": 2})),
                Some("{\"\u{1f600}\":2,\"\u{ff61}\":1}".to_string())
            );
        }

        #[test]
        fn objects_with_the_same_keys_in_any_order_are_equal() {
            let one = s(json!({"a": 1, "b": {"c": 2, "d": 3}}));
            let two = s(json!({"b": {"d": 3, "c": 2}, "a": 1}));
            assert_eq!(one, two);
        }
    }

    mod serde_shape {
        use super::*;

        #[test]
        fn tool_log_entry_state_is_lowercase() {
            assert_eq!(
                serde_json::to_value(ToolLogEntryState::Executing).unwrap(),
                json!("executing")
            );
            assert_eq!(
                serde_json::to_value(ToolLogEntryState::Reverted).unwrap(),
                json!("reverted")
            );
        }

        #[test]
        fn tool_log_entry_uses_camel_case_and_omits_absent_optionals() {
            let entry = ToolLogEntry {
                seq: 2,
                connector: "c".to_string(),
                method: "m".to_string(),
                args: None,
                result: None,
                requires_approval: true,
                ephemeral: None,
                state: ToolLogEntryState::Pending,
            };
            assert_eq!(
                serde_json::to_value(&entry).unwrap(),
                json!({"seq": 2, "connector": "c", "method": "m",
                       "requiresApproval": true, "state": "pending"})
            );
            let full = ToolLogEntry {
                args: Some(json!({"a": 1})),
                result: Some(json!(null)),
                ephemeral: Some(false),
                state: ToolLogEntryState::Applied,
                ..entry
            };
            assert_eq!(
                serde_json::to_value(&full).unwrap(),
                json!({"seq": 2, "connector": "c", "method": "m", "args": {"a": 1},
                       "result": null, "requiresApproval": true, "ephemeral": false,
                       "state": "applied"})
            );
        }

        #[test]
        fn execution_status_rolled_back_is_snake_case() {
            assert_eq!(
                serde_json::to_value(ExecutionStatus::RolledBack).unwrap(),
                json!("rolled_back")
            );
            assert_eq!(
                serde_json::to_value(ExecutionStatus::Paused).unwrap(),
                json!("paused")
            );
        }

        #[test]
        fn execution_state_uses_camel_case_and_a_hole_is_null() {
            let entry = ToolLogEntry {
                seq: 1,
                connector: "c".to_string(),
                method: "m".to_string(),
                args: None,
                result: Some(json!(7)),
                requires_approval: false,
                ephemeral: None,
                state: ToolLogEntryState::Applied,
            };
            let state = ExecutionState {
                id: "exec_1".to_string(),
                code: "x".to_string(),
                status: ExecutionStatus::Completed,
                log: vec![None, Some(entry)],
                result: None,
                error: None,
                logs: Some(vec!["l".to_string()]),
                connectors: None,
                created_at: 10,
                updated_at: 20,
            };
            assert_eq!(
                serde_json::to_value(&state).unwrap(),
                json!({"id": "exec_1", "code": "x", "status": "completed",
                       "log": [null, {"seq": 1, "connector": "c", "method": "m",
                                      "result": 7, "requiresApproval": false,
                                      "state": "applied"}],
                       "logs": ["l"], "createdAt": 10, "updatedAt": 20})
            );
        }

        #[test]
        fn pending_action_uses_camel_case_and_omits_absent_args() {
            let action = PendingAction {
                execution_id: "e".to_string(),
                seq: 3,
                connector: "c".to_string(),
                method: "m".to_string(),
                args: None,
            };
            assert_eq!(
                serde_json::to_value(&action).unwrap(),
                json!({"executionId": "e", "seq": 3, "connector": "c", "method": "m"})
            );
            let with_args = PendingAction {
                args: Some(json!([1])),
                ..action
            };
            assert_eq!(
                serde_json::to_value(&with_args).unwrap(),
                json!({"executionId": "e", "seq": 3, "connector": "c", "method": "m",
                       "args": [1]})
            );
        }

        #[test]
        fn tool_decision_has_three_forms() {
            assert_eq!(
                serde_json::to_string(&ToolDecision::Replay {
                    result: Some(json!({"a": 1}))
                })
                .unwrap(),
                r#"{"kind":"replay","result":{"a":1}}"#
            );
            assert_eq!(
                serde_json::to_string(&ToolDecision::Replay { result: None }).unwrap(),
                r#"{"kind":"replay"}"#
            );
            assert_eq!(
                serde_json::to_string(&ToolDecision::Execute { seq: 4 }).unwrap(),
                r#"{"kind":"execute","seq":4}"#
            );
            assert_eq!(
                serde_json::to_string(&ToolDecision::Pause { seq: 5 }).unwrap(),
                r#"{"kind":"pause","seq":5}"#
            );
        }
    }

    mod codemode_runtime {
        use super::*;
        use std::time::Duration;

        fn runtime() -> CodemodeRuntime {
            CodemodeRuntime::open_in_memory().unwrap()
        }

        async fn tick() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        fn sql(rt: &CodemodeRuntime, statement: &str) {
            rt.lock().execute_batch(statement).unwrap();
        }

        fn status_of(rt: &CodemodeRuntime, id: &str) -> String {
            rt.lock()
                .query_row(
                    "SELECT status FROM cm_executions WHERE id = ?",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap()
        }

        #[tokio::test]
        async fn the_schema_can_be_created_twice_on_one_file() {
            let path = std::env::temp_dir().join(format!(
                "ptc-runtime-test-{}-{}.sqlite",
                std::process::id(),
                now_ms()
            ));
            let id = {
                let rt = CodemodeRuntime::open(&path).unwrap();
                rt.begin("code", None).await.unwrap()
            };
            let rt = CodemodeRuntime::open(&path).unwrap();
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.code, "code");
            drop(rt);
            for suffix in ["", "-wal", "-shm"] {
                let mut name = path.clone().into_os_string();
                name.push(suffix);
                let _ = std::fs::remove_file(name);
            }
        }

        #[tokio::test]
        async fn begin_makes_an_id_with_a_timestamp_and_a_v4_uuid() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            let rest = id.strip_prefix("exec_").unwrap();
            let (stamp, uuid) = rest.split_once('_').unwrap();
            assert_eq!(stamp.len(), 16);
            assert!(stamp.bytes().all(|b| b.is_ascii_digit()));
            let parts: Vec<&str> = uuid.split('-').collect();
            assert_eq!(
                parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
                [8, 4, 4, 4, 12]
            );
            assert!(
                uuid.bytes()
                    .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            assert!(parts[2].starts_with('4'));
            assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
            let other = rt.begin("x", None).await.unwrap();
            assert_ne!(id, other);
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Running);
            assert_eq!(state.created_at, state.updated_at);
        }

        #[tokio::test]
        async fn begin_refuses_oversized_code() {
            let rt = runtime();
            assert!(rt.begin(&"a".repeat(1_000_000), None).await.is_ok());
            assert_eq!(
                rt.begin(&"a".repeat(1_000_001), None).await,
                Err(too_large_message("The execution code", 1_000_001))
            );
            // Counted in UTF-16 units: each emoji is two.
            assert!(rt.begin(&"😀".repeat(500_000), None).await.is_ok());
            let long = format!("{}a", "😀".repeat(500_000));
            assert_eq!(
                rt.begin(&long, None).await,
                Err(too_large_message("The execution code", 1_000_001))
            );
            assert_eq!(rt.list_executions(None).await.unwrap().len(), 2);
        }

        #[tokio::test]
        async fn begin_records_connectors_and_reads_them_back() {
            let rt = runtime();
            let with = rt
                .begin(
                    "x",
                    Some(BeginOptions {
                        max_executions: None,
                        connectors: Some(vec!["a".to_string(), "b".to_string()]),
                    }),
                )
                .await
                .unwrap();
            let without = rt.begin("x", None).await.unwrap();
            let stored: Option<String> = rt
                .lock()
                .query_row(
                    "SELECT connectors FROM cm_executions WHERE id = ?",
                    params![with],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored.as_deref(), Some(r#"["a","b"]"#));
            let state = rt.get_execution(&with).await.unwrap().unwrap();
            assert_eq!(
                state.connectors,
                Some(vec!["a".to_string(), "b".to_string()])
            );
            let state = rt.get_execution(&without).await.unwrap().unwrap();
            assert_eq!(state.connectors, None);
        }

        #[tokio::test]
        async fn resume_works_only_from_paused() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            assert_eq!(rt.resume("missing").await, Ok(None));
            for status in ["running", "completed", "error", "rejected", "rolled_back"] {
                sql(
                    &rt,
                    &format!("UPDATE cm_executions SET status = '{status}', updated_at = 5"),
                );
                assert_eq!(rt.resume(&id).await, Ok(None), "{status}");
                // No change: still the same status and timestamp.
                assert_eq!(status_of(&rt, &id), status);
                let state = rt.get_execution(&id).await.unwrap().unwrap();
                assert_eq!(state.updated_at, 5);
            }
            sql(&rt, "UPDATE cm_executions SET status = 'paused'");
            let state = rt.resume(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Running);
            assert!(state.updated_at > 5);
            assert_eq!(status_of(&rt, &id), "running");
        }

        #[tokio::test]
        async fn complete_stores_the_result_and_logs() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            let logs = vec!["one".to_string(), "two".to_string()];
            rt.complete(&id, Some(&json!({"a": [1, 2]})), Some(&logs))
                .await
                .unwrap();
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Completed);
            assert_eq!(state.result, Some(json!({"a": [1, 2]})));
            assert_eq!(state.logs, Some(logs));
            assert_eq!(
                rt.complete("nope", None, None).await,
                Err("No execution \"nope\"".to_string())
            );
        }

        #[tokio::test]
        async fn complete_stores_a_placeholder_for_an_oversized_result() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            let big = Value::String("a".repeat(1_000_001));
            rt.complete(&id, Some(&big), None).await.unwrap();
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Completed);
            let message = too_large_message("The final result", 1_000_003);
            assert_eq!(
                state.result,
                Some(Value::String(format!(
                    "[codemode: result omitted from the audit trail — {message}]"
                )))
            );
        }

        #[tokio::test]
        async fn fail_cuts_a_long_error() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            let long = format!("{}{}", "a".repeat(999_999), "😀");
            rt.fail(&id, &long, None).await.unwrap();
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Error);
            // The pair straddling the cut is dropped.
            assert_eq!(state.error, Some("a".repeat(999_999)));
            let short = rt.begin("x", None).await.unwrap();
            rt.fail(&short, "boom", Some(&["l".to_string()]))
                .await
                .unwrap();
            let state = rt.get_execution(&short).await.unwrap().unwrap();
            assert_eq!(state.error.as_deref(), Some("boom"));
            assert_eq!(state.logs, Some(vec!["l".to_string()]));
            assert_eq!(
                rt.fail("nope", "x", None).await,
                Err("No execution \"nope\"".to_string())
            );
        }

        #[test]
        fn stored_logs_is_null_for_none_and_empty() {
            assert_eq!(stored_logs(None), None);
            assert_eq!(stored_logs(Some(&[])), None);
            assert_eq!(
                stored_logs(Some(&["a".to_string(), "b".to_string()])),
                Some(r#"["a","b"]"#.to_string())
            );
        }

        #[test]
        fn stored_logs_halves_oversized_logs_with_a_note() {
            let note = "[codemode: earlier console output dropped — too large to record]";
            let logs: Vec<String> = (0..5)
                .map(|i| format!("{i}{}", "a".repeat(299_999)))
                .collect();
            // 5 entries: keep the last 5 - ceil(5/2) = 2, after the note.
            let stored = stored_logs(Some(&logs)).unwrap();
            let kept: Vec<String> = serde_json::from_str(&stored).unwrap();
            assert_eq!(kept, [note.to_string(), logs[3].clone(), logs[4].clone()]);
        }

        #[test]
        fn stored_logs_stops_when_a_round_changes_nothing() {
            // The TypeScript never ends on these.
            assert_eq!(
                stored_logs(Some(&["x".to_string(), "a".repeat(1_000_001)])),
                None
            );
            assert_eq!(
                stored_logs(Some(&[
                    "a".to_string(),
                    "b".to_string(),
                    "a".repeat(1_000_001)
                ])),
                None
            );
        }

        #[test]
        fn stored_logs_keeps_only_the_note_for_one_huge_entry() {
            let note = "[codemode: earlier console output dropped — too large to record]";
            let stored = stored_logs(Some(&["a".repeat(1_000_001)])).unwrap();
            assert_eq!(stored, json_stringify(&json!([note])));
        }

        #[tokio::test]
        async fn prune_keeps_the_newest_terminal_executions() {
            let rt = runtime();
            let running = rt.begin("running", None).await.unwrap();
            tick().await;
            let paused = rt.begin("paused", None).await.unwrap();
            sql(
                &rt,
                &format!("UPDATE cm_executions SET status = 'paused' WHERE id = '{paused}'"),
            );
            let mut done = Vec::new();
            for _ in 0..4 {
                tick().await;
                let id = rt.begin("done", None).await.unwrap();
                rt.complete(&id, None, None).await.unwrap();
                sql(
                    &rt,
                    &format!(
                        "INSERT INTO cm_log (execution_id, seq, connector, method, state)
                         VALUES ('{id}', 0, 'c', 'm', 'applied')"
                    ),
                );
                done.push(id);
            }
            assert_eq!(rt.prune_executions(Some(2)).await, Ok(2));
            assert!(rt.get_execution(&done[0]).await.unwrap().is_none());
            assert!(rt.get_execution(&done[1]).await.unwrap().is_none());
            assert!(rt.get_execution(&done[2]).await.unwrap().is_some());
            assert!(rt.get_execution(&done[3]).await.unwrap().is_some());
            assert!(rt.get_execution(&running).await.unwrap().is_some());
            assert!(rt.get_execution(&paused).await.unwrap().is_some());
            let log_rows: i64 = rt
                .lock()
                .query_row("SELECT COUNT(*) FROM cm_log", [], |row| row.get(0))
                .unwrap();
            assert_eq!(log_rows, 2);
            assert_eq!(rt.prune_executions(Some(2)).await, Ok(0));
            // `begin` prunes too, to `maxExecutions`, and spares the new run.
            let opts = BeginOptions {
                max_executions: Some(1),
                connectors: None,
            };
            tick().await;
            let fresh = rt.begin("x", Some(opts)).await.unwrap();
            assert!(rt.get_execution(&done[2]).await.unwrap().is_none());
            assert!(rt.get_execution(&done[3]).await.unwrap().is_some());
            assert!(rt.get_execution(&fresh).await.unwrap().is_some());
            // The default keeps 50.
            assert_eq!(rt.prune_executions(None).await, Ok(0));
        }

        #[tokio::test]
        async fn prune_with_a_negative_keep_slices_from_the_end() {
            let rt = runtime();
            let mut ids = Vec::new();
            for _ in 0..3 {
                let id = rt.begin("x", None).await.unwrap();
                rt.complete(&id, None, None).await.unwrap();
                ids.push(id);
                tick().await;
            }
            // `rows.slice(-1)` is the last row, the oldest.
            assert_eq!(rt.prune_executions(Some(-1)).await, Ok(1));
            assert!(rt.get_execution(&ids[0]).await.unwrap().is_none());
            assert!(rt.get_execution(&ids[1]).await.unwrap().is_some());
            assert!(rt.get_execution(&ids[2]).await.unwrap().is_some());
            // Past the length, `slice` starts at 0: everything goes.
            assert_eq!(rt.prune_executions(Some(-5)).await, Ok(2));
        }

        #[tokio::test]
        async fn prune_spares_the_protected_id() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            rt.complete(&id, None, None).await.unwrap();
            let other = rt.begin("x", None).await.unwrap();
            rt.complete(&other, None, None).await.unwrap();
            let conn = rt.lock();
            assert_eq!(prune_terminal(&conn, 0, Some(&id)), Ok(1));
            assert!(execution_row(&conn, &id).unwrap().is_some());
            assert!(execution_row(&conn, &other).unwrap().is_none());
        }

        #[tokio::test]
        async fn list_executions_is_newest_first_with_a_limit() {
            let rt = runtime();
            let mut ids = Vec::new();
            for code in ["a", "b", "c"] {
                ids.push(rt.begin(code, None).await.unwrap());
                tick().await;
            }
            let all = rt.list_executions(None).await.unwrap();
            assert_eq!(
                all.iter().map(|s| s.code.as_str()).collect::<Vec<_>>(),
                ["c", "b", "a"]
            );
            let two = rt.list_executions(Some(2)).await.unwrap();
            assert_eq!(
                two.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
                [ids[2].clone(), ids[1].clone()]
            );
            assert!(rt.list_executions(Some(0)).await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn delete_execution_reports_whether_it_existed_and_deletes_its_log() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            sql(
                &rt,
                &format!(
                    "INSERT INTO cm_log (execution_id, seq, connector, method, state)
                     VALUES ('{id}', 0, 'c', 'm', 'applied')"
                ),
            );
            assert_eq!(rt.delete_execution(&id).await, Ok(true));
            assert_eq!(rt.delete_execution(&id).await, Ok(false));
            assert!(rt.get_execution(&id).await.unwrap().is_none());
            let log_rows: i64 = rt
                .lock()
                .query_row("SELECT COUNT(*) FROM cm_log", [], |row| row.get(0))
                .unwrap();
            assert_eq!(log_rows, 0);
        }

        #[tokio::test]
        async fn assemble_gives_a_sparse_log() {
            let rt = runtime();
            let id = rt.begin("x", None).await.unwrap();
            sql(
                &rt,
                &format!(
                    "INSERT INTO cm_log (execution_id, seq, connector, method, args, result,
                                         requires_approval, ephemeral, state)
                     VALUES ('{id}', 0, 'c', 'm', '{{\"a\":1}}', NULL, 1, 0, 'pending');
                     INSERT INTO cm_log (execution_id, seq, connector, method, args, result,
                                         requires_approval, ephemeral, state)
                     VALUES ('{id}', 2, 'c', 'n', NULL, 'null', 0, 1, 'applied');"
                ),
            );
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.log.len(), 3);
            assert_eq!(
                state.log[0],
                Some(ToolLogEntry {
                    seq: 0,
                    connector: "c".to_string(),
                    method: "m".to_string(),
                    args: Some(json!({"a": 1})),
                    result: None,
                    requires_approval: true,
                    ephemeral: None,
                    state: ToolLogEntryState::Pending,
                })
            );
            assert_eq!(state.log[1], None);
            assert_eq!(
                state.log[2],
                Some(ToolLogEntry {
                    seq: 2,
                    connector: "c".to_string(),
                    method: "n".to_string(),
                    args: None,
                    result: Some(Value::Null),
                    requires_approval: false,
                    ephemeral: Some(true),
                    state: ToolLogEntryState::Applied,
                })
            );
        }
    }
}
