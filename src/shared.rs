//! Port of packages/codemode/src/shared.ts (codemode 0.5.9, 4d40001).
//!
//! Shared constants and types used by both the AI SDK (`./ai`) and
//! TanStack AI (`./tanstack-ai`) entry points.
//!
//! No dependency on `ai`, `@tanstack/ai`, or `zod`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::executor::{ToolProvider, ToolProviderTools};
use crate::executor_types::Executor;

pub const DEFAULT_DESCRIPTION: &str = r#"Execute code to achieve a goal.

Available:
{{types}}

Write an async arrow function in JavaScript that returns the result.
Do NOT use TypeScript syntax — no type annotations, interfaces, or generics.
Do NOT define named functions then call them — just write the arrow function body directly.

Example: async () => { const r = await codemode.searchWeb({ query: "test" }); return r; }"#;

// Rust port: stands in for TypeScript's `ToolProviderTools | ToolProvider[]`.
#[derive(Debug, Clone)]
pub enum CodeTools {
    Tools(ToolProviderTools),
    Providers(Vec<ToolProvider>),
}

impl From<ToolProviderTools> for CodeTools {
    fn from(tools: ToolProviderTools) -> Self {
        CodeTools::Tools(tools)
    }
}

impl From<Vec<ToolProvider>> for CodeTools {
    fn from(providers: Vec<ToolProvider>) -> Self {
        CodeTools::Providers(providers)
    }
}

#[derive(Clone)]
pub struct CreateCodeToolOptions {
    pub tools: CodeTools,
    // Rust port: shared and thread-safe, since `Executor` is `Send + Sync`.
    pub executor: Arc<dyn Executor>,
    /// Custom tool description. Use {{types}} as a placeholder for the generated type definitions.
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeInput {
    pub code: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodeOutput {
    // Rust port: `None` is JavaScript `undefined`; `Some(Value::Null)` is `null`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<Vec<String>>,
}

// Rust port: `isToolProviderArray` is not needed; matching on `CodeTools`
// tells the two forms apart.

/// Normalize the tools option into a list of ToolProviders.
/// Raw ToolSet/ToolDescriptors are wrapped as a single default provider.
// Rust port: returns owned clones, so identity (`toBe`) becomes equality of
// name and tool keys.
pub fn normalize_providers(tools: &CodeTools) -> Vec<ToolProvider> {
    match tools {
        CodeTools::Providers(providers) => providers.clone(),
        CodeTools::Tools(tools) => vec![ToolProvider {
            name: None,
            tools: tools.clone(),
            types: None,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor_types::tool_fn;
    use crate::tool_types::ToolDescriptor;
    use indexmap::IndexMap;
    use serde_json::json;

    fn tool(description: &str) -> ToolDescriptor {
        ToolDescriptor {
            description: Some(description.to_string()),
            input_schema: json!({}),
            output_schema: None,
            execute: Some(tool_fn(|_| async { Ok(json!({})) })),
            needs_approval: false,
        }
    }

    fn tools_of(entries: Vec<(&str, ToolDescriptor)>) -> ToolProviderTools {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    fn keys(tools: &ToolProviderTools) -> Vec<&str> {
        tools.keys().map(String::as_str).collect()
    }

    mod default_description {
        use super::*;

        #[test]
        fn should_contain_the_types_placeholder() {
            assert!(DEFAULT_DESCRIPTION.contains("{{types}}"));
        }

        #[test]
        fn should_instruct_the_llm_to_write_arrow_functions() {
            assert!(DEFAULT_DESCRIPTION.contains("async arrow function"));
        }
    }

    mod normalize_providers {
        use super::*;

        #[test]
        fn should_wrap_a_plain_tool_record_as_a_single_default_provider() {
            let tools = tools_of(vec![("myTool", tool("Test"))]);

            let providers = normalize_providers(&tools.clone().into());

            assert_eq!(providers.len(), 1);
            // Rust port: `toBe` identity becomes equality of the tool keys.
            assert_eq!(keys(&providers[0].tools), keys(&tools));
            assert_eq!(providers[0].name, None);
        }

        #[test]
        fn should_pass_through_an_array_of_tool_providers_unchanged() {
            let provider_a = ToolProvider {
                name: Some("a".into()),
                tools: tools_of(vec![("toolA", tool("A"))]),
                types: None,
            };
            let provider_b = ToolProvider {
                name: Some("b".into()),
                tools: tools_of(vec![("toolB", tool("B"))]),
                types: None,
            };

            let providers =
                normalize_providers(&vec![provider_a.clone(), provider_b.clone()].into());

            assert_eq!(providers.len(), 2);
            // Rust port: `toBe` identity becomes equality of name and tool keys.
            assert_eq!(providers[0].name, provider_a.name);
            assert_eq!(keys(&providers[0].tools), keys(&provider_a.tools));
            assert_eq!(providers[1].name, provider_b.name);
            assert_eq!(keys(&providers[1].tools), keys(&provider_b.tools));
        }

        #[test]
        fn should_handle_empty_array() {
            let providers = normalize_providers(&Vec::<ToolProvider>::new().into());
            assert!(providers.is_empty());
        }
    }

    // Rust port: extra tests (not in shared.test.ts)

    #[test]
    fn default_description_matches_the_source_text() {
        assert!(DEFAULT_DESCRIPTION.starts_with(
            "Execute code to achieve a goal.\n\nAvailable:\n{{types}}\n\nWrite an async"
        ));
        assert!(DEFAULT_DESCRIPTION.ends_with("return r; }"));
    }

    #[test]
    fn code_output_serializes_without_missing_fields() {
        let out = CodeOutput {
            result: Some(json!(3)),
            logs: None,
        };
        assert_eq!(serde_json::to_value(&out).unwrap(), json!({ "result": 3 }));
        let out = CodeOutput {
            result: Some(json!(3)),
            logs: Some(vec!["hi".into()]),
        };
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            json!({ "result": 3, "logs": ["hi"] })
        );
        assert_eq!(
            serde_json::to_value(CodeOutput::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn code_tools_converts_from_both_forms() {
        assert!(matches!(
            CodeTools::from(IndexMap::new()),
            CodeTools::Tools(_)
        ));
        assert!(matches!(
            CodeTools::from(Vec::<ToolProvider>::new()),
            CodeTools::Providers(_)
        ));
    }
}
