//! Port of packages/codemode/src/snippet.ts (codemode 0.5.9, 4d40001).
//!
//! Codemode snippets.
//!
//! A snippet is a saved sandbox script — a reusable code pattern that already
//! ran and worked. Snippets are durable: they live on the CodemodeRuntime
//! facet, are addressable by name, and accumulate over time as the developer
//! promotes working executions with `runtime.saveSnippet(name)`.
//!
//! Connectors provide raw capability. Snippets are recipes that worked. The
//! model reuses them (`codemode.run`, `codemode.search`); the developer decides
//! what is worth keeping.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A saved, addressable sandbox script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    /// Unique name. Appears in codemode.search and addresses codemode.run.
    pub name: String,
    /// Short description for search/catalog.
    pub description: String,
    /// The script — an async function source string, as written in the sandbox.
    pub code: String,
    /// When the snippet was saved (epoch ms).
    // Rust port: a JavaScript number, held as `i64`. Epoch milliseconds are
    // always whole, and `serde_json` would print an `f64` as `1700000000000.0`.
    pub saved_at: i64,
    /// Optional JSON Schema for the input passed to codemode.run(name, input).
    // Rust port: `unknown` is `Value`; `None` is `undefined` (key omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// Connector names the source execution ran with. Recorded so a later
    /// `codemode.run` can verify the required connectors are still configured on
    /// the runtime, with a clear error when one is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connectors: Option<Vec<String>>,
}

/// Options when promoting an execution's script to a saved snippet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSnippetOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// Execution to take the code from (from the tool output or listExecutions).
    pub execution_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Rust port: extra tests (not in snippet.test.ts; the TypeScript has none)

    #[test]
    fn snippet_round_trips_with_camel_case_keys() {
        let snippet = Snippet {
            name: "n".into(),
            description: "d".into(),
            code: "async () => 1".into(),
            saved_at: 1_700_000_000_000,
            input_schema: Some(json!({"type": "object"})),
            connectors: Some(vec!["github".into()]),
        };
        let value = serde_json::to_value(&snippet).unwrap();
        assert_eq!(
            value,
            json!({
                "name": "n",
                "description": "d",
                "code": "async () => 1",
                "savedAt": 1700000000000_i64,
                "inputSchema": {"type": "object"},
                "connectors": ["github"]
            })
        );
        assert_eq!(
            serde_json::to_string(&value["savedAt"]).unwrap(),
            "1700000000000"
        );
        let back: Snippet = serde_json::from_value(value).unwrap();
        assert_eq!(back, snippet);
    }

    #[test]
    fn snippet_omits_unset_optionals() {
        let snippet = Snippet {
            name: "n".into(),
            description: "d".into(),
            code: "c".into(),
            saved_at: 5,
            input_schema: None,
            connectors: None,
        };
        let value = serde_json::to_value(&snippet).unwrap();
        assert_eq!(
            value,
            json!({"name": "n", "description": "d", "code": "c", "savedAt": 5})
        );
        let back: Snippet = serde_json::from_value(value).unwrap();
        assert_eq!(back, snippet);
    }

    #[test]
    fn save_snippet_options_use_camel_case_and_omit_optionals() {
        let options = SaveSnippetOptions {
            description: None,
            input_schema: None,
            execution_id: "e1".into(),
        };
        let value = serde_json::to_value(&options).unwrap();
        assert_eq!(value, json!({"executionId": "e1"}));
        let back: SaveSnippetOptions = serde_json::from_value(value).unwrap();
        assert_eq!(back, options);
    }
}
