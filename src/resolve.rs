//! Port of packages/codemode/src/resolve.ts (codemode 0.5.9, 4d40001).
//!
//! Framework-agnostic tool resolution.
//!
//! Extracts execute functions from tool records and resolves ToolProviders
//! into ResolvedProviders — no dependency on the AI SDK or Zod.
//!
//! The AI SDK entry point (`./ai`) layers on schema validation via `asSchema`.

use indexmap::IndexMap;

use crate::executor::{ToolProvider, ToolProviderTools};
use crate::executor_types::{ResolvedProvider, ToolFn};
use crate::tool_types::ToolDescriptor;

// Rust port: `needs_approval` is a bool that stands in for the AI SDK's
// `needsApproval`, which is `true` or a function; either one counts.
fn has_needs_approval(t: &ToolDescriptor) -> bool {
    t.needs_approval
}

/// Filter out tools with needsApproval and return a clean copy.
pub fn filter_tools(tools: &ToolProviderTools) -> ToolProviderTools {
    let mut filtered = IndexMap::new();
    for (name, t) in tools {
        if !has_needs_approval(t) {
            filtered.insert(name.clone(), t.clone());
        }
    }
    filtered
}

/// Extract execute functions from tools, keyed by name.
/// This is the base version — no schema validation.
/// The AI SDK entry point overrides this with `asSchema`-based validation.
pub fn extract_fns(tools: &ToolProviderTools) -> IndexMap<String, ToolFn> {
    let mut fns = IndexMap::new();

    for (name, t) in tools {
        if let Some(execute) = &t.execute {
            fns.insert(name.clone(), execute.clone());
        }
    }

    fns
}

/// Resolve a ToolProvider into a ResolvedProvider ready for execution.
/// Filters out tools with `needsApproval`.
///
/// This version does NOT perform schema validation on inputs.
/// Import from `@cloudflare/codemode/ai` for the schema-validating version.
pub fn resolve_provider(provider: &ToolProvider) -> ResolvedProvider {
    let name = provider
        .name
        .clone()
        .unwrap_or_else(|| "codemode".to_string());
    let filtered = filter_tools(&provider.tools);
    ResolvedProvider {
        name,
        fns: extract_fns(&filtered),
        prelude: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor_types::tool_fn;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::sync::Mutex;

    /// A tool whose `execute` returns `result`.
    fn tool(description: &str, result: Value) -> ToolDescriptor {
        ToolDescriptor {
            description: Some(description.to_string()),
            input_schema: json!({}),
            output_schema: None,
            execute: Some(tool_fn(move |_| {
                let result = result.clone();
                async move { Ok(result) }
            })),
            needs_approval: false,
        }
    }

    fn tools_of(entries: Vec<(&str, ToolDescriptor)>) -> ToolProviderTools {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    fn keys<V>(m: &IndexMap<String, V>) -> Vec<&str> {
        m.keys().map(String::as_str).collect()
    }

    fn block_on<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(fut)
    }

    mod filter_tools {
        use super::*;

        #[test]
        fn should_pass_through_tools_without_needs_approval() {
            let tools = tools_of(vec![
                ("safe", tool("Safe tool", json!({ "ok": true }))),
                ("alsoSafe", tool("Also safe", json!({ "ok": true }))),
            ]);

            let filtered = filter_tools(&tools);
            assert_eq!(keys(&filtered), vec!["safe", "alsoSafe"]);
        }

        #[test]
        fn should_filter_out_tools_with_needs_approval_true() {
            let mut dangerous = tool("Dangerous tool", json!({ "deleted": true }));
            dangerous.needs_approval = true;
            let tools = tools_of(vec![
                ("safe", tool("Safe tool", json!({ "ok": true }))),
                ("dangerous", dangerous),
            ]);

            let filtered = filter_tools(&tools);
            assert_eq!(keys(&filtered), vec!["safe"]);
        }

        #[test]
        fn should_filter_out_tools_with_needs_approval_as_a_function() {
            // Rust port: `needsApproval: async () => true` becomes
            // `needs_approval: true`, the bool that stands in for both forms.
            let mut conditional = tool("Conditional approval", json!({}));
            conditional.needs_approval = true;
            let tools = tools_of(vec![
                ("safe", tool("Safe tool", json!({}))),
                ("conditional", conditional),
            ]);

            let filtered = filter_tools(&tools);
            assert_eq!(keys(&filtered), vec!["safe"]);
        }

        #[test]
        fn should_keep_tools_with_needs_approval_false() {
            let mut safe = tool("Explicitly safe tool", json!({ "ok": true }));
            safe.needs_approval = false;
            let tools = tools_of(vec![("safe", safe)]);

            let filtered = filter_tools(&tools);
            assert_eq!(keys(&filtered), vec!["safe"]);
        }

        #[test]
        fn should_keep_tools_with_needs_approval_explicitly_set_to_undefined_in_the_shape_but_not_actually_present()
         {
            // Rust port: a bool field is always present; the default `false`
            // is the closest to "not present".
            let tools = tools_of(vec![("tool", tool("Tool", json!({})))]);

            let filtered = filter_tools(&tools);
            assert_eq!(keys(&filtered), vec!["tool"]);
        }

        #[test]
        fn should_return_empty_record_for_empty_input() {
            let filtered = filter_tools(&IndexMap::new());
            assert!(keys(&filtered).is_empty());
        }
    }

    mod extract_fns {
        use super::*;

        #[test]
        fn should_extract_execute_functions_keyed_by_name() {
            let tools = tools_of(vec![("myTool", tool("Test", json!({ "result": "ok" })))]);

            let fns = extract_fns(&tools);
            assert_eq!(keys(&fns), vec!["myTool"]);
            assert!(fns.get("myTool").is_some());
        }

        #[test]
        fn should_skip_tools_without_execute() {
            let mut without = tool("No execute", json!({}));
            without.execute = None;
            let tools = tools_of(vec![
                ("withExecute", tool("Has execute", json!({}))),
                ("withoutExecute", without),
            ]);

            let fns = extract_fns(&tools);
            assert_eq!(keys(&fns), vec!["withExecute"]);
        }

        #[test]
        fn should_call_through_to_the_original_execute_function() {
            let seen: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_in = seen.clone();
            let mut echo = tool("Echo", json!({}));
            echo.execute = Some(tool_fn(move |args| {
                seen_in.lock().unwrap().push(args.clone());
                async move { Ok(json!({ "received": args[0] })) }
            }));
            let tools = tools_of(vec![("echo", echo)]);

            let fns = extract_fns(&tools);
            let result = block_on(fns["echo"](vec![json!({ "message": "hello" })]));

            assert_eq!(
                *seen.lock().unwrap(),
                vec![vec![json!({ "message": "hello" })]]
            );
            assert_eq!(result, Ok(json!({ "received": { "message": "hello" } })));
        }

        #[test]
        fn should_handle_multiple_tools() {
            let tools = tools_of(vec![
                ("a", tool("A", json!("a"))),
                ("b", tool("B", json!("b"))),
                ("c", tool("C", json!("c"))),
            ]);

            let fns = extract_fns(&tools);
            let mut names = keys(&fns);
            names.sort();
            assert_eq!(names, vec!["a", "b", "c"]);
        }
    }

    mod resolve_provider {
        use super::*;

        fn provider(name: Option<&str>, tools: ToolProviderTools) -> ToolProvider {
            ToolProvider {
                name: name.map(str::to_string),
                tools,
                types: None,
            }
        }

        #[test]
        fn should_resolve_with_default_codemode_namespace() {
            let p = provider(None, tools_of(vec![("myTool", tool("Test", json!({})))]));

            let resolved = resolve_provider(&p);
            assert_eq!(resolved.name, "codemode");
            assert_eq!(keys(&resolved.fns), vec!["myTool"]);
        }

        #[test]
        fn should_use_custom_namespace_name() {
            let p = provider(
                Some("github"),
                tools_of(vec![("listIssues", tool("List issues", json!([])))]),
            );

            let resolved = resolve_provider(&p);
            assert_eq!(resolved.name, "github");
        }

        #[test]
        fn should_filter_out_tools_with_needs_approval() {
            let mut dangerous = tool("Dangerous", json!({}));
            dangerous.needs_approval = true;
            let p = provider(
                None,
                tools_of(vec![
                    ("safe", tool("Safe", json!({}))),
                    ("dangerous", dangerous),
                ]),
            );

            let resolved = resolve_provider(&p);
            assert_eq!(keys(&resolved.fns), vec!["safe"]);
        }

        #[test]
        fn should_resolve_provider_namespace_and_functions() {
            let p = provider(
                Some("state"),
                tools_of(vec![("readFile", tool("Read file", json!("")))]),
            );

            let resolved = resolve_provider(&p);
            assert_eq!(resolved.name, "state");
            assert_eq!(keys(&resolved.fns), vec!["readFile"]);
        }

        #[test]
        fn should_produce_working_execute_functions() {
            let seen: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_in = seen.clone();
            let mut echo = tool("Echo", json!({}));
            echo.execute = Some(tool_fn(move |args| {
                seen_in.lock().unwrap().push(args.clone());
                async move { Ok(json!({ "echo": args[0] })) }
            }));
            let p = provider(None, tools_of(vec![("echo", echo)]));

            let resolved = resolve_provider(&p);
            let result = block_on(resolved.fns["echo"](vec![json!({ "msg": "hi" })]));

            assert_eq!(*seen.lock().unwrap(), vec![vec![json!({ "msg": "hi" })]]);
            assert_eq!(result, Ok(json!({ "echo": { "msg": "hi" } })));
        }
    }

    // Rust port: extra tests (not in resolve.test.ts)

    #[test]
    fn resolve_provider_leaves_prelude_unset() {
        let p = ToolProvider {
            name: None,
            tools: IndexMap::new(),
            types: None,
        };
        assert_eq!(resolve_provider(&p).prelude, None);
    }
}
