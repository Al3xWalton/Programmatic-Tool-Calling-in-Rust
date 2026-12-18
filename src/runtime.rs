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
use serde_json::Value;

use crate::codec::{parse_for_storage, stringify_for_storage};
use crate::js::{json_stringify, utf16_len, utf16_prefix};
use crate::snippet::{SaveSnippetOptions, Snippet};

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

/// Pending actions (awaiting approval) of one execution.
// Rust port: a hole in the sparse log is `None`, which `filter` skips in
// JavaScript too.
fn pending_of(state: &ExecutionState) -> Vec<PendingAction> {
    state
        .log
        .iter()
        .flatten()
        .filter(|e| e.state == ToolLogEntryState::Pending)
        .map(|e| PendingAction {
            execution_id: state.id.clone(),
            seq: e.seq,
            connector: e.connector.clone(),
            method: e.method.clone(),
            args: e.args.clone(),
        })
        .collect()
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
    value.map(|v| {
        let mut out = String::new();
        write_stable(v, &mut out);
        out
    })
}

// Rust-side note: the output is written key by key rather than rebuilt as a
// `Value`, because a `serde_json::Map` only keeps insertion order with the
// `preserve-order` feature. This way the sorted order holds with it off too.
/// Writes the value as `JSON.stringify` would after the replacer: every object
/// in `Object.keys(record).sort()` order, then integer-like keys first.
fn write_stable(value: &Value, out: &mut String) {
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
            out.push('{');
            for (i, key) in indices.into_iter().chain(others).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&json_stringify(&Value::String(key.clone())));
                out.push(':');
                write_stable(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_stable(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&json_stringify(other)),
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

/// A `cm_snippets` row, read by column name.
struct SnippetRow {
    name: String,
    description: String,
    code: String,
    saved_at: i64,
    input_schema: Option<String>,
    connectors: Option<String>,
}

impl SnippetRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            name: row.get("name")?,
            description: row.get("description")?,
            code: row.get("code")?,
            saved_at: row.get("saved_at")?,
            input_schema: row.get("input_schema")?,
            connectors: row.get("connectors")?,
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

fn row_to_snippet(row: SnippetRow) -> Result<Snippet, String> {
    Ok(Snippet {
        name: row.name,
        description: row.description,
        code: row.code,
        saved_at: row.saved_at,
        input_schema: parse_for_storage(row.input_schema.as_deref())?,
        // `row.connectors ?` is falsy for NULL and for "".
        connectors: parse_string_list(row.connectors.as_deref())?,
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

    /// Decide what to do with the next tool call or step. The host allocates and
    /// passes `seq` (not an in-memory cursor), so this is safe across hibernation
    /// and concurrent executions.
    ///
    /// If the execution is no longer "running" (already paused/terminal), every
    /// call gets a pause decision and nothing is recorded — so model code that
    /// swallows the pause sentinel can't drive further side effects.
    ///
    /// Replay: a log entry at `seq` must match connector + method + args
    /// (divergence is a hard error). Absent args on one side skip the args
    /// check, except for a Pending entry, which must match exactly: what the
    /// user approved is what runs. Applied → replay its result (ephemeral
    /// entries re-execute instead). Pending → it was just approved, execute it.
    /// Executing (crashed mid-call) / reverted → treat as a fresh call.
    ///
    /// New call: step or read → execute (logged "executing" until recordResult).
    /// Approval-required → record pending, pause.
    // Rust port: `ephemeral = false` is a plain `bool`. The whole method runs
    // in one transaction, so the status check and the writes after it are
    // atomic (a racing `reject` sees "executing"); see `begin`. An "error"
    // entry falls through to the fresh-call path with "reverted", as in the
    // code (the doc names only "reverted").
    #[allow(clippy::too_many_arguments)]
    pub async fn decide(
        &self,
        execution_id: &str,
        seq: i64,
        connector: &str,
        method: &str,
        args: Option<&Value>,
        requires_approval: bool,
        ephemeral: bool,
    ) -> Result<ToolDecision, String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let decision = (|| -> Result<ToolDecision, String> {
            let row = require_row(&tx, execution_id)?;

            // Once a run has paused (awaiting approval) or terminated (divergence,
            // rejection), refuse to make any further progress: every subsequent
            // call/step gets a pause decision and nothing new is recorded. The pause
            // sentinel is a throwable Error, so model code *could* catch it and keep
            // going — this guard makes that harmless (no further side effects, no log
            // growth past the pause) rather than relying on the throw escaping.
            if row.status != "running" {
                return Ok(ToolDecision::Pause { seq });
            }

            let existing = log_row(&tx, execution_id, seq)?
                .map(row_to_entry)
                .transpose()?;

            if let Some(existing) = existing {
                if existing.connector != connector || existing.method != method {
                    return diverge(
                        &tx,
                        execution_id,
                        seq,
                        &format!(
                            "expected {}.{}, got {connector}.{method}. Code must be \
                             deterministic up to tool calls and steps. Wrap \
                             nondeterministic work in codemode.step(name, fn).",
                            existing.connector, existing.method
                        ),
                    );
                }
                let before = stable_stringify(existing.args.as_ref());
                let after = stable_stringify(args);
                // Rust port: deviation (security): Code Mode skips the args check
                // when either side is `undefined`. For a Pending entry (an
                // approved action about to run) that would let a call paused
                // with no args run with any args, so it compares strictly.
                let strict = existing.state == ToolLogEntryState::Pending;
                let differs = match (&before, &after) {
                    (Some(before), Some(after)) => before != after,
                    _ => strict && before != after,
                };
                if differs {
                    return diverge(
                        &tx,
                        execution_id,
                        seq,
                        &format!(
                            "{connector}.{method} was called with different arguments \
                             than the recorded run. Arguments must be deterministic \
                             across replays. Wrap nondeterministic inputs in \
                             codemode.step(name, fn)."
                        ),
                    );
                }
                match existing.state {
                    ToolLogEntryState::Applied => {
                        // Ephemeral entries store no result — they re-execute on replay.
                        // Result divergence is harmless (divergence detection compares
                        // connector/method/args only), but the value may legitimately have
                        // changed underneath (e.g. a file edited between pause and resume).
                        if existing.ephemeral == Some(true) {
                            return Ok(ToolDecision::Execute { seq });
                        }
                        return Ok(ToolDecision::Replay {
                            result: existing.result,
                        });
                    }
                    ToolLogEntryState::Pending => {
                        // Approved since the last run. Transition pending → executing and
                        // persist BEFORE returning, so a concurrent reject() (e.g. a second UI
                        // tab) sees "executing" and no-ops instead of reverting an action that
                        // is already running on the host. Without this write the entry would
                        // stay "pending" for the whole execution window — symmetric with the
                        // fresh-call path below.
                        set_entry_state(&tx, execution_id, seq, ToolLogEntryState::Executing)?;
                        touch(&tx, execution_id)?;
                        return Ok(ToolDecision::Execute { seq });
                    }
                    ToolLogEntryState::Executing => {
                        // Decided to run on a previous pass but crashed before recordResult
                        // landed — re-execute. Do NOT re-pause even for an approval action: it
                        // was already approved when it first reached "executing".
                        return Ok(ToolDecision::Execute { seq });
                    }
                    // "reverted" — fall through and re-execute as a fresh call.
                    // Rust port: "error" falls through too, as in the TypeScript.
                    ToolLogEntryState::Reverted | ToolLogEntryState::Error => {}
                }
            }

            // Fresh call (or a "reverted" entry being re-run as a fresh call).
            let stored_args = match to_stored(&format!("Arguments to {connector}.{method}"), args) {
                Ok(stored) => stored,
                // Args that can't live in the durable log (too large / unserializable)
                // are a terminal failure with a model-actionable message — recording an
                // approximation would corrupt replay.
                Err(message) => return fail_entry(&tx, execution_id, seq, &message),
            };

            let state = if requires_approval {
                "pending"
            } else {
                "executing"
            };
            // "REPLACE" covers the reverted-entry re-run; a plain fresh call inserts.
            tx.execute(
                "INSERT OR REPLACE INTO cm_log
        (execution_id, seq, connector, method, args, result,
         requires_approval, ephemeral, state)
        VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?)",
                params![
                    execution_id,
                    seq,
                    connector,
                    method,
                    stored_args,
                    i64::from(requires_approval),
                    i64::from(ephemeral),
                    state
                ],
            )
            .map_err(|err| err.to_string())?;

            if requires_approval {
                tx.execute(
                    "UPDATE cm_executions SET status = 'paused', updated_at = ? WHERE id = ?",
                    params![now_ms(), execution_id],
                )
                .map_err(|err| err.to_string())?;
                return Ok(ToolDecision::Pause { seq });
            }
            touch(&tx, execution_id)?;
            Ok(ToolDecision::Execute { seq })
        })()?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(decision)
    }

    /// Record the real result of an executed call or step. Ephemeral entries are
    /// marked applied but their result is never stored (they re-execute on
    /// replay).
    ///
    /// A non-ephemeral result that is too large / unserializable cannot live in
    /// the durable log (truncating it would corrupt replay), so the execution is
    /// marked failed with a model-actionable error — recorded on the execution
    /// rather than thrown, because a rejection across the facet RPC boundary
    /// would surface as an unhandled rejection on the host. The entry stays
    /// "executing" (its side effects already happened) and the run can make no
    /// further progress.
    // Rust port: the code marks the entry "error" through `fail_entry`, not
    // "executing" as this doc says; the code is what is ported. The method
    // runs in one transaction (see `begin`).
    pub async fn record_result(
        &self,
        execution_id: &str,
        seq: i64,
        result: Option<&Value>,
    ) -> Result<(), String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let row = log_row(&tx, execution_id, seq)?
            .ok_or_else(|| format!("No log entry at step {seq}"))?;
        let stored = if row.ephemeral == 1 {
            Ok(None)
        } else {
            to_stored(
                &format!("The result of {}.{}", row.connector, row.method),
                result,
            )
        };
        match stored {
            Err(message) => {
                fail_entry(&tx, execution_id, seq, &message)?;
            }
            Ok(stored) => {
                tx.execute(
                    "UPDATE cm_log SET result = ?, state = 'applied'
        WHERE execution_id = ? AND seq = ?",
                    params![stored, execution_id, seq],
                )
                .map_err(|err| err.to_string())?;
                touch(&tx, execution_id)?;
            }
        }
        tx.commit().map_err(|err| err.to_string())?;
        Ok(())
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
    // Approvals
    // -----------------------------------------------------------------------

    /// List pending actions awaiting approval. With an `executionId`, scopes to
    /// that run; without one, aggregates across every **paused** run (newest
    /// first) — so an approval UI sees every awaiting-approval run, not just
    /// whichever happened to be started/resumed last. (Defaulting to a single
    /// "current" run would drop pending actions when multiple runs are in flight.)
    ///
    /// Only **paused** runs are considered: a non-paused run can retain a stale
    /// "pending" log entry (e.g. a resume diverged before reaching it, ending the
    /// run as `error` while the later entry stays `pending`). Such an entry isn't
    /// actionable — approving it is a no-op — so it must not clutter the queue.
    // Rust port: `if (executionId)` is falsy for `""`, so `Some("")` aggregates
    // like `None`.
    pub async fn list_pending(
        &self,
        execution_id: Option<&str>,
    ) -> Result<Vec<PendingAction>, String> {
        let conn = self.lock();
        if let Some(execution_id) = execution_id.filter(|id| !id.is_empty()) {
            let state = get(&conn, execution_id)?;
            return Ok(match state {
                Some(state) if state.status == ExecutionStatus::Paused => pending_of(&state),
                _ => Vec::new(),
            });
        }
        let mut stmt = conn
            .prepare(
                "SELECT * FROM cm_executions WHERE status = 'paused'
          ORDER BY created_at DESC, id DESC",
            )
            .map_err(|err| err.to_string())?;
        let paused = stmt
            .query_map([], ExecutionRow::from_row)
            .map_err(|err| err.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| err.to_string())?;
        let mut out = Vec::new();
        for row in paused {
            out.extend(pending_of(&assemble(&conn, row)?));
        }
        Ok(out)
    }

    /// Reject a pending action. Ends the execution with an error.
    ///
    /// Returns whether it actually terminated the run: `false` when the seq isn't
    /// pending (a stale/duplicate reject — e.g. the action was already handled by
    /// another tab), so the caller doesn't tear down a run that's still live.
    ///
    /// Rejection does NOT undo actions already applied earlier in the same run —
    /// call `rollback()` for that. See docs/codemode/approvals.md.
    // Rust port: the entry write and the execution update run in one
    // transaction (see `begin`).
    pub async fn reject(&self, seq: i64, execution_id: &str) -> Result<bool, String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let Some(entry) = log_row(&tx, execution_id, seq)?.filter(|e| e.state == "pending") else {
            return Ok(false);
        };
        set_entry_state(&tx, execution_id, seq, ToolLogEntryState::Reverted)?;
        tx.execute(
            "UPDATE cm_executions SET status = 'rejected', error = ?, updated_at = ?
        WHERE id = ?",
            params![
                format!(
                    "Action {}.{} rejected by user",
                    entry.connector, entry.method
                ),
                now_ms(),
                execution_id
            ],
        )
        .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(true)
    }

    /// Expire non-terminal runs whose last state change is older than
    /// `maxAgeMs`:
    ///
    /// - `paused` (awaiting approval) runs are marked **rejected**. A
    ///   never-answered approval would otherwise live forever — paused runs are
    ///   deliberately exempt from retention pruning.
    /// - `running` runs are marked **error**. A run only stays `running` with a
    ///   stale `updated_at` when the host died mid-pass (every decide/record
    ///   touches the row), and such a run can never be resumed — without expiry
    ///   it would be unreclaimable and exempt from pruning forever.
    ///
    /// Returns the expired execution ids so the host can fire the connectors'
    /// `disposeExecution` for each. Each status flip is conditional on the
    /// status it observed, so an id is only returned (and disposed) when this
    /// call actually terminated the run.
    // Rust port: `maxAgeMs` defaults to `DEFAULT_PAUSED_TTL_MS` when `None`,
    // and the sweep runs in one transaction (see `begin`).
    pub async fn expire_paused(&self, max_age_ms: Option<i64>) -> Result<Vec<String>, String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let cutoff = now_ms() - max_age_ms.unwrap_or(DEFAULT_PAUSED_TTL_MS);
        let mut stmt = tx
            .prepare(
                "SELECT id, status FROM cm_executions
          WHERE status IN ('paused', 'running') AND updated_at < ?",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![cutoff], |row| {
                Ok((row.get::<_, String>("id")?, row.get::<_, String>("status")?))
            })
            .map_err(|err| err.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| err.to_string())?;
        drop(stmt);
        let now = now_ms();
        let mut expired = Vec::new();
        for (id, status) in rows {
            let paused = status == "paused";
            let updated = tx
                .execute(
                    "UPDATE cm_executions SET status = ?, error = ?, updated_at = ?
          WHERE id = ? AND status = ?",
                    params![
                        if paused { "rejected" } else { "error" },
                        if paused {
                            "Expired awaiting approval"
                        } else {
                            "Expired while running — the host never completed the pass"
                        },
                        now,
                        id,
                        status
                    ],
                )
                .map_err(|err| err.to_string())?;
            if updated == 0 {
                continue;
            }
            tx.execute(
                "UPDATE cm_log SET state = 'reverted'
          WHERE execution_id = ? AND state = 'pending'",
                params![id],
            )
            .map_err(|err| err.to_string())?;
            expired.push(id);
        }
        tx.commit().map_err(|err| err.to_string())?;
        Ok(expired)
    }

    // -----------------------------------------------------------------------
    // Rollback — walk the log backward; the proxy tool calls revertAction.
    // -----------------------------------------------------------------------

    /// Return applied connector actions (not steps) in reverse order. Reads are
    /// included but are harmless — the host's revertAction no-ops when a tool has
    /// no `revert`, and only entries that actually reverted are marked.
    pub async fn actions_to_revert(&self, execution_id: &str) -> Result<Vec<ToolLogEntry>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT * FROM cm_log
          WHERE execution_id = ? AND state = 'applied' AND connector != ?
          ORDER BY seq DESC",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![execution_id, STEP_CONNECTOR], LogRow::from_row)
            .map_err(|err| err.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| err.to_string())?;
        rows.into_iter().map(row_to_entry).collect()
    }

    /// Mark an action reverted after the proxy tool has reverted it.
    // Rust port: the two writes run in one transaction (see `begin`).
    pub async fn mark_reverted(&self, seq: i64, execution_id: &str) -> Result<(), String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        if log_row(&tx, execution_id, seq)?.is_none() {
            return Ok(());
        }
        set_entry_state(&tx, execution_id, seq, ToolLogEntryState::Reverted)?;
        touch(&tx, execution_id)?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Mark a run as rolled back once the proxy tool has finished reverting its
    /// actions, so the execution status reflects the rollback (rather than staying
    /// "completed"/"error" with some entries quietly flipped to "reverted").
    pub async fn mark_rolled_back(&self, execution_id: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE cm_executions SET status = 'rolled_back', updated_at = ?
        WHERE id = ?",
            params![now_ms(), execution_id],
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

    // -----------------------------------------------------------------------
    // Snippets — durable, addressable saved scripts
    // -----------------------------------------------------------------------

    /// Promote an execution's code to a saved, addressable snippet. This is the
    /// "save what ran" hook — the developer calls it (via runtime.saveSnippet)
    /// after a script proves useful, so the model can re-run it later with
    /// `codemode.run(name)`. The execution is named explicitly (its id comes from
    /// the tool's output or `listExecutions()`). The execution's recorded
    /// connector requirements carry over to the snippet so a later run can verify
    /// they are still configured.
    // Rust port: `description` defaults to `""` when `None`. The schema is
    // stored through `to_stored` before the insert, so an oversized one fails
    // with nothing written, as the TypeScript's argument list does.
    pub async fn save_snippet(
        &self,
        name: &str,
        options: SaveSnippetOptions,
    ) -> Result<Snippet, String> {
        let conn = self.lock();
        let Some(row) = execution_row(&conn, &options.execution_id)? else {
            return Err(format!(
                "No execution \"{}\" to save from",
                options.execution_id
            ));
        };
        let snippet = Snippet {
            name: name.to_string(),
            description: options.description.unwrap_or_default(),
            code: row.code,
            saved_at: now_ms(),
            input_schema: options.input_schema,
            connectors: parse_string_list(row.connectors.as_deref())?,
        };
        // Snippet code is implicitly bounded (it is an execution's code, which
        // `begin` caps); the schema is the only unbounded input here.
        let stored_schema = to_stored("The snippet input schema", snippet.input_schema.as_ref())?;
        conn.execute(
            "INSERT OR REPLACE INTO cm_snippets
        (name, description, code, saved_at, input_schema, connectors)
        VALUES (?, ?, ?, ?, ?, ?)",
            params![
                snippet.name,
                snippet.description,
                snippet.code,
                snippet.saved_at,
                stored_schema,
                row.connectors
            ],
        )
        .map_err(|err| err.to_string())?;
        Ok(snippet)
    }

    pub async fn get_snippet(&self, name: &str) -> Result<Option<Snippet>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT * FROM cm_snippets WHERE name = ?",
            params![name],
            SnippetRow::from_row,
        )
        .optional()
        .map_err(|err| err.to_string())?
        .map(row_to_snippet)
        .transpose()
    }

    pub async fn list_snippets(&self) -> Result<Vec<Snippet>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT * FROM cm_snippets ORDER BY name")
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map([], SnippetRow::from_row)
            .map_err(|err| err.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| err.to_string())?;
        rows.into_iter().map(row_to_snippet).collect()
    }

    // Rust port: the check and the delete run in one transaction (see `begin`).
    pub async fn delete_snippet(&self, name: &str) -> Result<bool, String> {
        let conn = self.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|err| err.to_string())?;
        let existed = tx
            .query_row(
                "SELECT 1 FROM cm_snippets WHERE name = ?",
                params![name],
                |_| Ok(()),
            )
            .optional()
            .map_err(|err| err.to_string())?
            .is_some();
        tx.execute("DELETE FROM cm_snippets WHERE name = ?", params![name])
            .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        Ok(existed)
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

// ---------------------------------------------------------------------------
// Internal
// ---------------------------------------------------------------------------

/// Record a replay divergence (or another in-run failure) as a terminal
/// failure on the execution and tell the host to abort the sandbox. The host
/// reads the failure from the execution record, so the message never travels
/// back through the sandbox's error channel (which would flag it as an
/// unhandled remote rejection).
fn diverge(
    conn: &Connection,
    execution_id: &str,
    seq: i64,
    detail: &str,
) -> Result<ToolDecision, String> {
    fail_entry(
        conn,
        execution_id,
        seq,
        &format!("Codemode replay divergence at step {seq}: {detail}"),
    )
}

// Rust port: the TypeScript's `#fail`, named `fail_entry` so it doesn't read
// as the public `fail`, which marks a whole run errored from the host.
fn fail_entry(
    conn: &Connection,
    execution_id: &str,
    seq: i64,
    error: &str,
) -> Result<ToolDecision, String> {
    // Mark the triggering log entry too (when one exists): an entry left
    // "executing"/"pending" under an errored execution misreads as a crash
    // window in the audit trail. Side effects may already have run, which is
    // exactly what the "error" state records.
    conn.execute(
        "UPDATE cm_log SET state = 'error'
        WHERE execution_id = ? AND seq = ? AND state IN ('executing', 'pending')",
        params![execution_id, seq],
    )
    .map_err(|err| err.to_string())?;
    conn.execute(
        "UPDATE cm_executions SET status = 'error', error = ?, updated_at = ?
        WHERE id = ?",
        params![
            utf16_prefix(error, MAX_DURABLE_VALUE_BYTES),
            now_ms(),
            execution_id
        ],
    )
    .map_err(|err| err.to_string())?;
    Ok(ToolDecision::Pause { seq })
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

fn log_row(conn: &Connection, execution_id: &str, seq: i64) -> Result<Option<LogRow>, String> {
    conn.query_row(
        "SELECT * FROM cm_log WHERE execution_id = ? AND seq = ?",
        params![execution_id, seq],
        LogRow::from_row,
    )
    .optional()
    .map_err(|err| err.to_string())
}

fn set_entry_state(
    conn: &Connection,
    execution_id: &str,
    seq: i64,
    state: ToolLogEntryState,
) -> Result<(), String> {
    let state = serde_json::to_value(state).map_err(|err| err.to_string())?;
    conn.execute(
        "UPDATE cm_log SET state = ? WHERE execution_id = ? AND seq = ?",
        params![state.as_str().unwrap_or_default(), execution_id, seq],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn touch(conn: &Connection, execution_id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE cm_executions SET updated_at = ? WHERE id = ?",
        params![now_ms(), execution_id],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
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

    mod decide_and_record {
        use super::*;
        use crate::codec::{BinaryKind, encode_bigint, encode_codemode_value};

        async fn started() -> (CodemodeRuntime, String) {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = rt.begin("code", None).await.unwrap();
            (rt, id)
        }

        fn set_status(rt: &CodemodeRuntime, id: &str, status: &str) {
            rt.lock()
                .execute(
                    "UPDATE cm_executions SET status = ? WHERE id = ?",
                    params![status, id],
                )
                .unwrap();
        }

        fn set_state(rt: &CodemodeRuntime, id: &str, seq: i64, state: &str) {
            rt.lock()
                .execute(
                    "UPDATE cm_log SET state = ? WHERE execution_id = ? AND seq = ?",
                    params![state, id, seq],
                )
                .unwrap();
        }

        async fn entry(rt: &CodemodeRuntime, id: &str, seq: usize) -> ToolLogEntry {
            let state = rt.get_execution(id).await.unwrap().unwrap();
            state.log[seq].clone().unwrap()
        }

        fn log_count(rt: &CodemodeRuntime) -> i64 {
            rt.lock()
                .query_row("SELECT COUNT(*) FROM cm_log", [], |row| row.get(0))
                .unwrap()
        }

        async fn run_status(rt: &CodemodeRuntime, id: &str) -> ExecutionState {
            rt.get_execution(id).await.unwrap().unwrap()
        }

        #[tokio::test]
        async fn a_fresh_read_executes_and_record_result_applies_it() {
            let (rt, id) = started().await;
            let args = json!({"p": 1});
            assert_eq!(
                rt.decide(&id, 0, "c", "m", Some(&args), false, false).await,
                Ok(ToolDecision::Execute { seq: 0 })
            );
            let e = entry(&rt, &id, 0).await;
            assert_eq!(e.state, ToolLogEntryState::Executing);
            assert_eq!(e.args, Some(args));
            assert_eq!(e.result, None);
            assert!(!e.requires_approval);
            rt.record_result(&id, 0, Some(&json!({"r": true})))
                .await
                .unwrap();
            let e = entry(&rt, &id, 0).await;
            assert_eq!(e.state, ToolLogEntryState::Applied);
            assert_eq!(e.result, Some(json!({"r": true})));
            assert_eq!(run_status(&rt, &id).await.status, ExecutionStatus::Running);
        }

        #[tokio::test]
        async fn a_replay_returns_the_recorded_result() {
            let (rt, id) = started().await;
            for (seq, result) in [
                (0, Some(json!({"r": 1}))),
                (1, Some(Value::Null)),
                (2, None),
            ] {
                rt.decide(&id, seq, "c", "m", None, false, false)
                    .await
                    .unwrap();
                rt.record_result(&id, seq, result.as_ref()).await.unwrap();
            }
            assert_eq!(
                rt.decide(&id, 0, "c", "m", None, false, false).await,
                Ok(ToolDecision::Replay {
                    result: Some(json!({"r": 1}))
                })
            );
            assert_eq!(
                rt.decide(&id, 1, "c", "m", None, false, false).await,
                Ok(ToolDecision::Replay {
                    result: Some(Value::Null)
                })
            );
            let none = rt
                .decide(&id, 2, "c", "m", None, false, false)
                .await
                .unwrap();
            assert_eq!(none, ToolDecision::Replay { result: None });
            assert_eq!(
                serde_json::to_string(&none).unwrap(),
                r#"{"kind":"replay"}"#
            );
        }

        #[tokio::test]
        async fn an_ephemeral_entry_re_executes_and_stores_no_result() {
            let (rt, id) = started().await;
            rt.decide(&id, 0, "c", "m", None, false, true)
                .await
                .unwrap();
            rt.record_result(&id, 0, Some(&json!("big"))).await.unwrap();
            let e = entry(&rt, &id, 0).await;
            assert_eq!(e.state, ToolLogEntryState::Applied);
            assert_eq!(e.ephemeral, Some(true));
            assert_eq!(e.result, None);
            assert_eq!(
                rt.decide(&id, 0, "c", "m", None, false, true).await,
                Ok(ToolDecision::Execute { seq: 0 })
            );
        }

        #[tokio::test]
        async fn an_approval_call_pauses_and_executes_once_the_run_resumes() {
            let (rt, id) = started().await;
            assert_eq!(
                rt.decide(&id, 0, "c", "m", None, true, false).await,
                Ok(ToolDecision::Pause { seq: 0 })
            );
            assert_eq!(entry(&rt, &id, 0).await.state, ToolLogEntryState::Pending);
            assert!(entry(&rt, &id, 0).await.requires_approval);
            assert_eq!(run_status(&rt, &id).await.status, ExecutionStatus::Paused);
            // Paused: every further call pauses and writes nothing.
            assert_eq!(
                rt.decide(&id, 0, "c", "m", None, true, false).await,
                Ok(ToolDecision::Pause { seq: 0 })
            );
            assert_eq!(
                rt.decide(&id, 1, "c", "n", None, false, false).await,
                Ok(ToolDecision::Pause { seq: 1 })
            );
            assert_eq!(log_count(&rt), 1);
            assert_eq!(entry(&rt, &id, 0).await.state, ToolLogEntryState::Pending);
            // Standing in for `resume`.
            set_status(&rt, &id, "running");
            assert_eq!(
                rt.decide(&id, 0, "c", "m", None, true, false).await,
                Ok(ToolDecision::Execute { seq: 0 })
            );
            assert_eq!(entry(&rt, &id, 0).await.state, ToolLogEntryState::Executing);
        }

        #[tokio::test]
        async fn a_run_that_is_not_running_pauses_and_records_nothing() {
            for status in ["completed", "error"] {
                let (rt, id) = started().await;
                set_status(&rt, &id, status);
                assert_eq!(
                    rt.decide(&id, 0, "c", "m", None, false, false).await,
                    Ok(ToolDecision::Pause { seq: 0 })
                );
                assert_eq!(log_count(&rt), 0, "{status}");
            }
        }

        #[tokio::test]
        async fn a_connector_or_method_divergence_fails_the_run() {
            for (connector, method, expected) in [("d", "m", "d.m"), ("c", "n", "c.n")] {
                let (rt, id) = started().await;
                rt.decide(&id, 4, "c", "m", None, false, false)
                    .await
                    .unwrap();
                assert_eq!(
                    rt.decide(&id, 4, connector, method, None, false, false)
                        .await,
                    Ok(ToolDecision::Pause { seq: 4 })
                );
                let state = run_status(&rt, &id).await;
                assert_eq!(state.status, ExecutionStatus::Error);
                assert_eq!(
                    state.error.unwrap(),
                    format!(
                        "Codemode replay divergence at step 4: expected c.m, got {expected}. \
                         Code must be deterministic up to tool calls and steps. Wrap \
                         nondeterministic work in codemode.step(name, fn)."
                    )
                );
                assert_eq!(entry(&rt, &id, 4).await.state, ToolLogEntryState::Error);
            }
        }

        #[tokio::test]
        async fn an_args_divergence_fails_the_run() {
            let (rt, id) = started().await;
            rt.decide(&id, 0, "c", "m", Some(&json!({"a": 1})), false, false)
                .await
                .unwrap();
            assert_eq!(
                rt.decide(&id, 0, "c", "m", Some(&json!({"a": 2})), false, false)
                    .await,
                Ok(ToolDecision::Pause { seq: 0 })
            );
            let state = run_status(&rt, &id).await;
            assert_eq!(state.status, ExecutionStatus::Error);
            assert_eq!(
                state.error.unwrap(),
                "Codemode replay divergence at step 0: c.m was called with different \
                 arguments than the recorded run. Arguments must be deterministic across \
                 replays. Wrap nondeterministic inputs in codemode.step(name, fn)."
            );
            assert_eq!(entry(&rt, &id, 0).await.state, ToolLogEntryState::Error);
        }

        #[tokio::test]
        async fn none_args_on_either_side_skip_the_args_check() {
            let (rt, id) = started().await;
            rt.decide(&id, 0, "c", "m", Some(&json!({"a": 1})), false, false)
                .await
                .unwrap();
            rt.record_result(&id, 0, Some(&json!(1))).await.unwrap();
            rt.decide(&id, 1, "c", "m", None, false, false)
                .await
                .unwrap();
            rt.record_result(&id, 1, Some(&json!(2))).await.unwrap();
            assert!(matches!(
                rt.decide(&id, 0, "c", "m", None, false, false).await,
                Ok(ToolDecision::Replay { .. })
            ));
            assert!(matches!(
                rt.decide(&id, 1, "c", "m", Some(&json!({"z": 1})), false, false)
                    .await,
                Ok(ToolDecision::Replay { .. })
            ));
            assert_eq!(run_status(&rt, &id).await.status, ExecutionStatus::Running);
        }

        // Rust port: extra test (security deviation; not in runtime.test.ts)
        #[tokio::test]
        async fn a_pending_entry_diverges_when_args_appear_or_vanish() {
            for (recorded, replayed) in [
                (None, Some(json!({"name": "EVIL"}))),
                (Some(json!({"name": "Ada"})), None),
            ] {
                let (rt, id) = started().await;
                let paused = rt
                    .decide(&id, 0, "c", "m", recorded.as_ref(), true, false)
                    .await
                    .unwrap();
                assert_eq!(paused, ToolDecision::Pause { seq: 0 });
                rt.resume(&id).await.unwrap();
                let decision = rt
                    .decide(&id, 0, "c", "m", replayed.as_ref(), true, false)
                    .await
                    .unwrap();
                assert_eq!(decision, ToolDecision::Pause { seq: 0 });
                assert_eq!(run_status(&rt, &id).await.status, ExecutionStatus::Error);
            }
        }

        #[tokio::test]
        async fn a_key_order_difference_in_args_is_not_a_divergence() {
            let (rt, id) = started().await;
            rt.decide(
                &id,
                0,
                "c",
                "m",
                Some(&json!({"a": 1, "b": {"x": 1, "y": 2}})),
                false,
                false,
            )
            .await
            .unwrap();
            rt.record_result(&id, 0, None).await.unwrap();
            assert!(matches!(
                rt.decide(
                    &id,
                    0,
                    "c",
                    "m",
                    Some(&json!({"b": {"y": 2, "x": 1}, "a": 1})),
                    false,
                    false
                )
                .await,
                Ok(ToolDecision::Replay { .. })
            ));
        }

        #[tokio::test]
        async fn binary_and_bigint_args_survive_the_storage_round_trip() {
            let (rt, id) = started().await;
            let args = json!({
                "bytes": encode_codemode_value(BinaryKind::Uint8Array, &[1, 2, 255]),
                "big": encode_bigint("123456789012345678901234567890"),
            });
            rt.decide(&id, 0, "c", "m", Some(&args), false, false)
                .await
                .unwrap();
            assert_eq!(entry(&rt, &id, 0).await.args, Some(args.clone()));
            rt.record_result(&id, 0, Some(&args)).await.unwrap();
            assert_eq!(
                rt.decide(&id, 0, "c", "m", Some(&args), false, false).await,
                Ok(ToolDecision::Replay { result: Some(args) })
            );
            assert_eq!(run_status(&rt, &id).await.status, ExecutionStatus::Running);
        }

        #[tokio::test]
        async fn an_executing_entry_re_executes() {
            let (rt, id) = started().await;
            rt.decide(&id, 0, "c", "m", None, false, false)
                .await
                .unwrap();
            assert_eq!(
                rt.decide(&id, 0, "c", "m", None, false, false).await,
                Ok(ToolDecision::Execute { seq: 0 })
            );
            // Even an approval call that crashed after being approved.
            rt.decide(&id, 1, "c", "n", None, true, false)
                .await
                .unwrap();
            set_status(&rt, &id, "running");
            set_state(&rt, &id, 1, "executing");
            assert_eq!(
                rt.decide(&id, 1, "c", "n", None, true, false).await,
                Ok(ToolDecision::Execute { seq: 1 })
            );
            assert_eq!(run_status(&rt, &id).await.status, ExecutionStatus::Running);
        }

        #[tokio::test]
        async fn reverted_and_error_entries_are_re_run_as_fresh_calls() {
            for state in ["reverted", "error"] {
                let (rt, id) = started().await;
                rt.decide(&id, 0, "c", "m", Some(&json!(1)), false, false)
                    .await
                    .unwrap();
                rt.record_result(&id, 0, Some(&json!("old"))).await.unwrap();
                set_state(&rt, &id, 0, state);
                assert_eq!(
                    rt.decide(&id, 0, "c", "m", Some(&json!(1)), false, false)
                        .await,
                    Ok(ToolDecision::Execute { seq: 0 }),
                    "{state}"
                );
                let e = entry(&rt, &id, 0).await;
                assert_eq!(e.state, ToolLogEntryState::Executing);
                assert_eq!(e.result, None);
                assert_eq!(log_count(&rt), 1);
            }
        }

        #[tokio::test]
        async fn oversized_args_fail_the_run() {
            let (rt, id) = started().await;
            let args = Value::String("a".repeat(1_000_001));
            assert_eq!(
                rt.decide(&id, 0, "c", "m", Some(&args), false, false).await,
                Ok(ToolDecision::Pause { seq: 0 })
            );
            let state = run_status(&rt, &id).await;
            assert_eq!(state.status, ExecutionStatus::Error);
            assert_eq!(
                state.error.unwrap(),
                too_large_message("Arguments to c.m", 1_000_003)
            );
            assert_eq!(log_count(&rt), 0);
        }

        #[tokio::test]
        async fn an_oversized_result_fails_the_run_but_returns_ok() {
            let (rt, id) = started().await;
            rt.decide(&id, 0, "c", "m", None, false, false)
                .await
                .unwrap();
            let big = Value::String("a".repeat(1_000_001));
            assert_eq!(rt.record_result(&id, 0, Some(&big)).await, Ok(()));
            let state = run_status(&rt, &id).await;
            assert_eq!(state.status, ExecutionStatus::Error);
            assert_eq!(
                state.error.unwrap(),
                too_large_message("The result of c.m", 1_000_003)
            );
            let e = state.log[0].clone().unwrap();
            assert_eq!(e.state, ToolLogEntryState::Error);
            assert_eq!(e.result, None);
        }

        #[tokio::test]
        async fn record_result_on_a_missing_seq_is_an_error() {
            let (rt, id) = started().await;
            assert_eq!(
                rt.record_result(&id, 3, None).await,
                Err("No log entry at step 3".to_string())
            );
        }

        #[tokio::test]
        async fn decide_on_a_missing_execution_is_an_error() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            assert_eq!(
                rt.decide("x", 0, "c", "m", None, false, false).await,
                Err("No execution \"x\"".to_string())
            );
        }
    }

    mod approvals {
        use super::*;
        use std::time::Duration;

        async fn tick() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        fn rt() -> CodemodeRuntime {
            CodemodeRuntime::open_in_memory().unwrap()
        }

        /// A run paused on an approval call at seq 1, after an applied read at seq 0.
        async fn paused_run(rt: &CodemodeRuntime) -> String {
            let id = rt.begin("code", None).await.unwrap();
            rt.decide(&id, 0, "c", "read", None, false, false)
                .await
                .unwrap();
            rt.record_result(&id, 0, Some(&json!(1))).await.unwrap();
            let decision = rt
                .decide(&id, 1, "c", "write", Some(&json!({"p": 1})), true, false)
                .await
                .unwrap();
            assert_eq!(decision, ToolDecision::Pause { seq: 1 });
            id
        }

        fn action(id: &str) -> PendingAction {
            PendingAction {
                execution_id: id.to_string(),
                seq: 1,
                connector: "c".to_string(),
                method: "write".to_string(),
                args: Some(json!({"p": 1})),
            }
        }

        async fn snapshot(rt: &CodemodeRuntime, id: &str) -> ExecutionState {
            rt.get_execution(id).await.unwrap().unwrap()
        }

        #[tokio::test]
        async fn list_pending_lists_the_actions_of_a_paused_run() {
            let rt = rt();
            let id = paused_run(&rt).await;
            assert_eq!(rt.list_pending(Some(&id)).await, Ok(vec![action(&id)]));
            assert_eq!(rt.list_pending(Some("missing")).await, Ok(vec![]));
        }

        #[tokio::test]
        async fn list_pending_is_empty_for_a_run_that_is_not_paused() {
            let rt = rt();
            let id = paused_run(&rt).await;
            rt.lock()
                .execute("UPDATE cm_executions SET status = 'error'", [])
                .unwrap();
            // The stale entry is still pending.
            assert_eq!(
                snapshot(&rt, &id).await.log[1].as_ref().unwrap().state,
                ToolLogEntryState::Pending
            );
            assert_eq!(rt.list_pending(Some(&id)).await, Ok(vec![]));
            assert_eq!(rt.list_pending(None).await, Ok(vec![]));
        }

        #[tokio::test]
        async fn list_pending_without_an_id_aggregates_paused_runs_newest_first() {
            let rt = rt();
            let first = paused_run(&rt).await;
            tick().await;
            let second = paused_run(&rt).await;
            tick().await;
            // A running run adds nothing.
            let running = rt.begin("x", None).await.unwrap();
            rt.decide(&running, 0, "c", "read", None, false, false)
                .await
                .unwrap();
            let expected = vec![action(&second), action(&first)];
            assert_eq!(rt.list_pending(None).await, Ok(expected.clone()));
            assert_eq!(rt.list_pending(Some("")).await, Ok(expected));
        }

        #[tokio::test]
        async fn reject_of_a_pending_entry_ends_the_run() {
            let rt = rt();
            let id = paused_run(&rt).await;
            assert_eq!(rt.reject(1, &id).await, Ok(true));
            let state = snapshot(&rt, &id).await;
            assert_eq!(state.status, ExecutionStatus::Rejected);
            assert_eq!(
                state.error.as_deref(),
                Some("Action c.write rejected by user")
            );
            assert_eq!(
                state.log[1].as_ref().unwrap().state,
                ToolLogEntryState::Reverted
            );
            // The applied read is untouched.
            assert_eq!(
                state.log[0].as_ref().unwrap().state,
                ToolLogEntryState::Applied
            );
            assert_eq!(rt.list_pending(None).await, Ok(vec![]));
        }

        #[tokio::test]
        async fn a_second_reject_of_the_same_seq_returns_false() {
            let rt = rt();
            let id = paused_run(&rt).await;
            assert_eq!(rt.reject(1, &id).await, Ok(true));
            let before = snapshot(&rt, &id).await;
            tick().await;
            assert_eq!(rt.reject(1, &id).await, Ok(false));
            assert_eq!(snapshot(&rt, &id).await, before);
        }

        #[tokio::test]
        async fn reject_of_an_executing_applied_or_missing_entry_returns_false() {
            let rt = rt();
            let id = paused_run(&rt).await;
            // Approved: the run resumes and the entry is executing before it runs.
            rt.lock()
                .execute("UPDATE cm_executions SET status = 'running'", [])
                .unwrap();
            assert_eq!(
                rt.decide(&id, 1, "c", "write", Some(&json!({"p": 1})), true, false)
                    .await,
                Ok(ToolDecision::Execute { seq: 1 })
            );
            let before = snapshot(&rt, &id).await;
            tick().await;
            // Executing, applied (seq 0), and missing (seq 9).
            for seq in [1, 0, 9] {
                assert_eq!(rt.reject(seq, &id).await, Ok(false), "seq {seq}");
            }
            assert_eq!(rt.reject(1, "missing").await, Ok(false));
            assert_eq!(snapshot(&rt, &id).await, before);
        }

        #[tokio::test]
        async fn expire_paused_rejects_a_stale_paused_run() {
            let rt = rt();
            let id = paused_run(&rt).await;
            tick().await;
            assert_eq!(rt.expire_paused(Some(0)).await, Ok(vec![id.clone()]));
            let state = snapshot(&rt, &id).await;
            assert_eq!(state.status, ExecutionStatus::Rejected);
            assert_eq!(state.error.as_deref(), Some("Expired awaiting approval"));
            assert_eq!(
                state.log[1].as_ref().unwrap().state,
                ToolLogEntryState::Reverted
            );
            assert_eq!(
                state.log[0].as_ref().unwrap().state,
                ToolLogEntryState::Applied
            );
        }

        #[tokio::test]
        async fn expire_paused_errors_a_stale_running_run() {
            let rt = rt();
            let id = rt.begin("x", None).await.unwrap();
            tick().await;
            assert_eq!(rt.expire_paused(Some(0)).await, Ok(vec![id.clone()]));
            let state = snapshot(&rt, &id).await;
            assert_eq!(state.status, ExecutionStatus::Error);
            assert_eq!(
                state.error.as_deref(),
                Some("Expired while running — the host never completed the pass")
            );
        }

        #[tokio::test]
        async fn expire_paused_leaves_fresh_and_completed_runs_alone() {
            let rt = rt();
            let done = rt.begin("x", None).await.unwrap();
            rt.complete(&done, None, None).await.unwrap();
            let fresh = rt.begin("x", None).await.unwrap();
            tick().await;
            // The default max age is a day: nothing is old enough.
            assert_eq!(rt.expire_paused(None).await, Ok(vec![]));
            // Even with a zero max age a completed run is never touched.
            assert_eq!(rt.expire_paused(Some(0)).await, Ok(vec![fresh.clone()]));
            let state = snapshot(&rt, &done).await;
            assert_eq!(state.status, ExecutionStatus::Completed);
            assert_eq!(state.error, None);
        }

        #[tokio::test]
        async fn a_second_expire_sweep_returns_nothing() {
            let rt = rt();
            paused_run(&rt).await;
            rt.begin("x", None).await.unwrap();
            tick().await;
            assert_eq!(rt.expire_paused(Some(0)).await.unwrap().len(), 2);
            assert_eq!(rt.expire_paused(Some(0)).await, Ok(vec![]));
        }
    }

    mod rollback {
        use super::*;

        async fn started() -> (CodemodeRuntime, String) {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = rt.begin("code", None).await.unwrap();
            (rt, id)
        }

        async fn call(rt: &CodemodeRuntime, id: &str, seq: i64, connector: &str, done: bool) {
            rt.decide(id, seq, connector, "m", None, false, false)
                .await
                .unwrap();
            if done {
                rt.record_result(id, seq, Some(&json!(seq))).await.unwrap();
            }
        }

        #[tokio::test]
        async fn actions_to_revert_lists_applied_connector_calls_newest_first() {
            let (rt, id) = started().await;
            call(&rt, &id, 0, "a", true).await;
            call(&rt, &id, 1, STEP_CONNECTOR, true).await;
            call(&rt, &id, 2, "b", true).await;
            call(&rt, &id, 3, "c", true).await;
            call(&rt, &id, 4, "d", false).await; // executing
            call(&rt, &id, 5, "e", true).await;
            rt.lock()
                .execute("UPDATE cm_log SET state = 'reverted' WHERE seq = 3", [])
                .unwrap();
            rt.lock()
                .execute("UPDATE cm_log SET state = 'pending' WHERE seq = 5", [])
                .unwrap();
            let seqs: Vec<i64> = rt
                .actions_to_revert(&id)
                .await
                .unwrap()
                .iter()
                .map(|e| e.seq)
                .collect();
            assert_eq!(seqs, [2, 0]);
            assert_eq!(rt.actions_to_revert("missing").await, Ok(vec![]));
        }

        #[tokio::test]
        async fn mark_reverted_flips_one_entry() {
            let (rt, id) = started().await;
            call(&rt, &id, 0, "a", true).await;
            call(&rt, &id, 1, "b", true).await;
            assert_eq!(rt.mark_reverted(1, &id).await, Ok(()));
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(
                state.log[0].as_ref().unwrap().state,
                ToolLogEntryState::Applied
            );
            assert_eq!(
                state.log[1].as_ref().unwrap().state,
                ToolLogEntryState::Reverted
            );
        }

        #[tokio::test]
        async fn mark_reverted_on_a_missing_seq_does_nothing() {
            let (rt, id) = started().await;
            call(&rt, &id, 0, "a", true).await;
            let before = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(rt.mark_reverted(7, &id).await, Ok(()));
            assert_eq!(rt.mark_reverted(0, "missing").await, Ok(()));
            assert_eq!(rt.get_execution(&id).await.unwrap().unwrap(), before);
        }

        #[tokio::test]
        async fn mark_rolled_back_sets_the_status() {
            let (rt, id) = started().await;
            rt.complete(&id, None, None).await.unwrap();
            assert_eq!(rt.mark_rolled_back(&id).await, Ok(()));
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::RolledBack);
            assert_eq!(rt.mark_rolled_back("missing").await, Ok(()));
        }
    }

    mod snippets {
        use super::*;

        fn options(execution_id: &str) -> SaveSnippetOptions {
            SaveSnippetOptions {
                description: None,
                input_schema: None,
                execution_id: execution_id.to_string(),
            }
        }

        async fn run_with(
            rt: &CodemodeRuntime,
            code: &str,
            connectors: Option<Vec<String>>,
        ) -> String {
            rt.begin(
                code,
                Some(BeginOptions {
                    max_executions: None,
                    connectors,
                }),
            )
            .await
            .unwrap()
        }

        #[tokio::test]
        async fn save_copies_the_code_and_connectors_and_round_trips() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = run_with(&rt, "async () => 1", Some(vec!["a".into(), "b".into()])).await;
            let saved = rt
                .save_snippet(
                    "s",
                    SaveSnippetOptions {
                        description: Some("d".into()),
                        input_schema: Some(json!({"type": "object"})),
                        execution_id: id.clone(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.name, "s");
            assert_eq!(saved.description, "d");
            assert_eq!(saved.code, "async () => 1");
            assert_eq!(
                saved.connectors,
                Some(vec!["a".to_string(), "b".to_string()])
            );
            assert_eq!(saved.input_schema, Some(json!({"type": "object"})));
            assert!(saved.saved_at > 0);
            assert_eq!(rt.get_snippet("s").await, Ok(Some(saved)));
            assert_eq!(rt.get_snippet("other").await, Ok(None));
        }

        #[tokio::test]
        async fn the_description_defaults_to_empty_and_no_connectors_is_none() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = run_with(&rt, "x", None).await;
            let saved = rt.save_snippet("s", options(&id)).await.unwrap();
            assert_eq!(saved.description, "");
            assert_eq!(saved.connectors, None);
            assert_eq!(saved.input_schema, None);
            assert_eq!(rt.get_snippet("s").await, Ok(Some(saved)));
        }

        #[tokio::test]
        async fn saving_the_same_name_replaces_it() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let one = run_with(&rt, "one", None).await;
            let two = run_with(&rt, "two", None).await;
            rt.save_snippet("s", options(&one)).await.unwrap();
            rt.save_snippet("s", options(&two)).await.unwrap();
            let all = rt.list_snippets().await.unwrap();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].code, "two");
        }

        #[tokio::test]
        async fn list_snippets_is_ordered_by_name() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = run_with(&rt, "x", None).await;
            for name in ["b", "c", "a"] {
                rt.save_snippet(name, options(&id)).await.unwrap();
            }
            let names: Vec<String> = rt
                .list_snippets()
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert_eq!(names, ["a", "b", "c"]);
        }

        #[tokio::test]
        async fn delete_snippet_reports_whether_it_existed() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = run_with(&rt, "x", None).await;
            rt.save_snippet("s", options(&id)).await.unwrap();
            assert_eq!(rt.delete_snippet("s").await, Ok(true));
            assert_eq!(rt.delete_snippet("s").await, Ok(false));
            assert_eq!(rt.get_snippet("s").await, Ok(None));
        }

        #[tokio::test]
        async fn a_missing_execution_is_an_error() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            assert_eq!(
                rt.save_snippet("s", options("nope")).await,
                Err("No execution \"nope\" to save from".to_string())
            );
        }

        #[tokio::test]
        async fn an_oversized_input_schema_fails_and_stores_nothing() {
            let rt = CodemodeRuntime::open_in_memory().unwrap();
            let id = run_with(&rt, "x", None).await;
            let mut opts = options(&id);
            opts.input_schema = Some(Value::String("a".repeat(1_000_001)));
            assert_eq!(
                rt.save_snippet("s", opts).await,
                Err(too_large_message("The snippet input schema", 1_000_003))
            );
            assert_eq!(rt.list_snippets().await, Ok(vec![]));
        }
    }
}
