//! Port of packages/codemode/src/connectors/types.ts (codemode 0.5.9, 4d40001).
//!
//! Connector types: annotations, execution lifecycle statuses, the
//! `describe()` result, and the shapes `codemode.search` and
//! `codemode.describe` return inside the sandbox.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::json_schema_types::JsonSchemaToolDescriptors;

// ---------------------------------------------------------------------------
// Annotations — per-method permissions/classification.
// ---------------------------------------------------------------------------

/// Replay policy for the durable log.
// Rust port: TypeScript's `"log" | "reexecute"` string union.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Replay {
    Log,
    Reexecute,
}

// Rust port: `None` is a key that is not set (`undefined`), and is left out of
// the serialized form, so an annotation holds only the keys that are set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// Requires user approval before executing. Unannotated methods execute immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_approval: Option<bool>,
    /// Replay policy for the durable log. `"reexecute"` marks the call ephemeral:
    /// its result is never stored, and a replay re-executes the call instead of
    /// replaying a recorded result. Only valid for idempotent reads — the call
    /// runs again on every resume pass. Keeps large read results (file contents,
    /// directory listings) out of the durable log. Defaults to `"log"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<Replay>,
}

// ---------------------------------------------------------------------------
// Execution lifecycle — context for per-execution resources.
// ---------------------------------------------------------------------------

/// Passed to a tool's `execute`/`revert` so a connector knows which codemode
/// execution the call belongs to. The id is stable across a run's pause/resume
/// passes, so it's the right key for a per-execution resource (e.g. a browser
/// session) that must survive a pause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecuteContext {
    /// The codemode execution this call belongs to. Stable across pause/resume.
    pub execution_id: String,
}

/// Terminal outcome of a codemode execution, passed to
/// `CodemodeConnector::dispose_execution`. These mirror the terminal subset of
/// the runtime's `ExecutionStatus`; a `paused` run is *not* terminal — it may
/// resume later — so it is deliberately absent here.
///
/// - `completed`   — the run finished and returned a result.
/// - `error`       — the run threw or hit a replay divergence.
/// - `rejected`    — a pending action was rejected by the user.
/// - `rolled_back` — the run's applied effects were reverted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEndStatus {
    Completed,
    Error,
    Rejected,
    RolledBack,
}

/// Outcome of a single execution *pass*, passed to
/// `CodemodeConnector::on_pass_end`. Unlike `ExecutionEndStatus` this includes
/// `"paused"`: a pass that ends awaiting approval is not terminal (the
/// execution may resume later), but the pass itself is over — per-pass
/// resources (an open socket, a lease) should be released even though
/// per-execution resources (a session) must survive.
// Rust port: `ExecutionEndStatus | "paused"` is an enum of its own, with a
// `From<ExecutionEndStatus>` for the union's first member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassEndStatus {
    Completed,
    Error,
    Rejected,
    RolledBack,
    Paused,
}

impl From<ExecutionEndStatus> for PassEndStatus {
    fn from(status: ExecutionEndStatus) -> Self {
        match status {
            ExecutionEndStatus::Completed => PassEndStatus::Completed,
            ExecutionEndStatus::Error => PassEndStatus::Error,
            ExecutionEndStatus::Rejected => PassEndStatus::Rejected,
            ExecutionEndStatus::RolledBack => PassEndStatus::RolledBack,
        }
    }
}

// ---------------------------------------------------------------------------
// Connector description — returned by describe() RPC.
// ---------------------------------------------------------------------------

// Rust port: `JsonSchemaToolDescriptor` has no serde derive, so this type has
// none either; add both together if the durable log needs to store it.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectorDescription {
    pub name: String,
    pub instructions: Option<String>,
    pub descriptors: JsonSchemaToolDescriptors,
    // Rust port: `Record` is an `IndexMap`, keeping insertion order.
    pub annotations: Option<IndexMap<String, ToolAnnotations>>,
}

// ---------------------------------------------------------------------------
// Search result shape — structured, returned by codemode.search inside sandbox.
// ---------------------------------------------------------------------------

// Rust port: TypeScript's `"method" | "snippet"` string union.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchKind {
    Method,
    Snippet,
}

// Rust port: these shapes go to the sandbox as JSON, where `undefined` fields
// are dropped, so `None` is left out. `score` is an integer, as in
// TypeScript's sum of whole terms and `Math.round`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub path: String,
    pub connector: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether invoking this method pauses for approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_approval: Option<bool>,
    pub kind: SearchKind,
    pub score: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchOutput {
    pub results: Vec<SearchResult>,
    pub total: usize,
    pub truncated: bool,
}

// ---------------------------------------------------------------------------
// Describe result shape — returned by codemode.describe inside sandbox.
// ---------------------------------------------------------------------------

// Rust port: TypeScript's `"connector" | "method" | "snippet"` string union.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DescribeKind {
    Connector,
    Method,
    Snippet,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DescribeOutput {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether invoking this method pauses for approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_approval: Option<bool>,
    pub types: String,
    pub kind: DescribeKind,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Rust port: extra tests (not in connectors.test.ts; types.ts has no tests)

    #[test]
    fn annotations_hold_only_the_keys_that_are_set() {
        let none = ToolAnnotations::default();
        assert_eq!(serde_json::to_value(&none).unwrap(), json!({}));
        let approval = ToolAnnotations {
            requires_approval: Some(true),
            replay: None,
        };
        assert_eq!(
            serde_json::to_value(&approval).unwrap(),
            json!({"requiresApproval": true})
        );
        let both = ToolAnnotations {
            requires_approval: Some(true),
            replay: Some(Replay::Reexecute),
        };
        let value = serde_json::to_value(&both).unwrap();
        assert_eq!(
            value,
            json!({"requiresApproval": true, "replay": "reexecute"})
        );
        assert_eq!(
            serde_json::from_value::<ToolAnnotations>(value).unwrap(),
            both
        );
        assert_eq!(serde_json::to_value(Replay::Log).unwrap(), json!("log"));
    }

    #[test]
    fn statuses_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_value(ExecutionEndStatus::RolledBack).unwrap(),
            json!("rolled_back")
        );
        assert_eq!(
            serde_json::to_value(PassEndStatus::Paused).unwrap(),
            json!("paused")
        );
        assert_eq!(
            PassEndStatus::from(ExecutionEndStatus::RolledBack),
            PassEndStatus::RolledBack
        );
        assert_eq!(
            serde_json::from_value::<ExecutionEndStatus>(json!("rolled_back")).unwrap(),
            ExecutionEndStatus::RolledBack
        );
    }

    #[test]
    fn tool_execute_context_uses_camel_case() {
        let ctx = ToolExecuteContext {
            execution_id: "e1".into(),
        };
        assert_eq!(
            serde_json::to_value(&ctx).unwrap(),
            json!({"executionId": "e1"})
        );
    }

    #[test]
    fn search_output_shape() {
        let output = SearchOutput {
            results: vec![
                SearchResult {
                    path: "items.listItems".into(),
                    connector: "items".into(),
                    method: "listItems".into(),
                    description: None,
                    requires_approval: Some(true),
                    kind: SearchKind::Method,
                    score: 513,
                },
                SearchResult {
                    path: "snip".into(),
                    connector: "".into(),
                    method: "snip".into(),
                    description: Some("d".into()),
                    requires_approval: None,
                    kind: SearchKind::Snippet,
                    score: 1,
                },
            ],
            total: 2,
            truncated: false,
        };
        let value = serde_json::to_value(&output).unwrap();
        assert_eq!(
            value,
            json!({
                "results": [
                    {"path": "items.listItems", "connector": "items", "method": "listItems",
                     "requiresApproval": true, "kind": "method", "score": 513},
                    {"path": "snip", "connector": "", "method": "snip",
                     "description": "d", "kind": "snippet", "score": 1}
                ],
                "total": 2,
                "truncated": false
            })
        );
        assert_eq!(
            serde_json::from_value::<SearchOutput>(value).unwrap(),
            output
        );
    }

    #[test]
    fn describe_output_shape() {
        let output = DescribeOutput {
            path: "items".into(),
            description: None,
            requires_approval: None,
            types: "declare const items: {}".into(),
            kind: DescribeKind::Connector,
        };
        let value = serde_json::to_value(&output).unwrap();
        assert_eq!(
            value,
            json!({"path": "items", "types": "declare const items: {}", "kind": "connector"})
        );
        assert_eq!(
            serde_json::from_value::<DescribeOutput>(value).unwrap(),
            output
        );
    }
}
