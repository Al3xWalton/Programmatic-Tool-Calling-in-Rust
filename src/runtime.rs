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

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::js::json_stringify;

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
}
