//! Port of packages/codemode/src/tool.ts (codemode 0.5.9, 4d40001).
//!
//! The AI SDK entry point's code tool: `create_code_tool` turns tools and an
//! executor into the single "code" tool a model calls.

use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::executor::{ToolProvider, ToolProviderTools};
use crate::executor_types::{Executor, ResolvedProvider, ToolFn};
use crate::js::{json_stringify, replace_first};
use crate::resolve::filter_tools;
use crate::run_code::run_code;
use crate::shared::{
    CodeInput, CodeOutput, CreateCodeToolOptions, DEFAULT_DESCRIPTION, normalize_providers,
};
use crate::tool_types::{ToolDescriptors, generate_types};

// Rust port: Zod's `z.object({ code: z.string().describe(...) })` is its JSON
// Schema, written out. The AI SDK's own conversion may add a `$schema` key;
// it is left out here.
fn code_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": {
                "type": "string",
                "description": "JavaScript async arrow function to execute"
            }
        },
        "required": ["code"],
        "additionalProperties": false
    })
}

// Rust port: the AI SDK's `TypeValidationError` message, from
// `@ai-sdk/provider` 4.0.40 (the version `ai` 7.0.188 depends on,
// src/errors/type-validation-error.ts). `cause` stands in for the message of
// the cause: the TypeScript prints Zod's, and here it is jsonschema's.
fn type_validation_error(value: &Value, cause: &str) -> String {
    format!(
        "Type validation failed: Value: {}.\nError message: {cause}",
        json_stringify(value)
    )
}

/// Extract execute functions from tools, keyed by name.
/// Wraps each with schema validation via AI SDK's `asSchema` when available.
// Rust port: `asSchema` becomes the `jsonschema` crate, which validates the
// tool's JSON Schema (draft 2020-12 by default, or the draft its `$schema`
// names). `rawSchema != null` becomes "not `Value::Null`"; a schema that does
// not compile (invalid, or a `$ref` that can't be resolved, since the crate is
// built without network or file resolution) means no validation, as a
// TypeScript schema without a `validate` function runs unchecked.
pub(crate) fn extract_fns(tools: &ToolProviderTools) -> IndexMap<String, ToolFn> {
    let mut fns: IndexMap<String, ToolFn> = IndexMap::new();

    for (name, t) in tools {
        let Some(execute) = t.execute.clone() else {
            continue;
        };
        let raw_schema = &t.input_schema;

        let validator = if raw_schema.is_null() {
            None
        } else {
            jsonschema::validator_for(raw_schema).ok().map(Arc::new)
        };

        let f: ToolFn = match validator {
            Some(validator) => Arc::new(move |args: Vec<Value>| {
                let validator = validator.clone();
                let execute = execute.clone();
                Box::pin(async move {
                    // `async (args) => ...` takes the first argument only. A
                    // missing one is `undefined` in JavaScript, which isn't
                    // JSON, so it is validated as `null`.
                    let value = args.into_iter().next().unwrap_or(Value::Null);
                    let errors: Vec<String> = validator
                        .iter_errors(&value)
                        .map(|error| error.to_string())
                        .collect();
                    if !errors.is_empty() {
                        return Err(type_validation_error(&value, &errors.join("; ")));
                    }
                    execute(vec![value]).await
                })
            }),
            None => execute,
        };
        fns.insert(name.clone(), f);
    }

    fns
}

/// Wrap raw AI SDK tools into a ToolProvider under the default "codemode" namespace.
///
/// Example (TypeScript):
///
/// ```text
/// createCodeTool({
///   tools: [aiTools(myTools), { name: "db", tools: dbTools }],
///   executor,
/// });
/// ```
pub fn ai_tools(tools: ToolDescriptors) -> ToolProvider {
    ToolProvider {
        name: None,
        tools,
        types: None,
    }
}

/// Resolve a ToolProvider into a ResolvedProvider ready for execution.
/// Filters out tools with `needsApproval` and validates inputs via AI SDK's `asSchema`.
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

// Rust port: stands in for the AI SDK's `Tool<CodeInput, CodeOutput>`: the
// description and input schema a model is shown, and `execute`.
#[derive(Clone)]
pub struct CodeTool {
    pub description: String,
    pub input_schema: Value,
    executor: Arc<dyn Executor>,
    providers: Vec<ResolvedProvider>,
}

impl std::fmt::Debug for CodeTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeTool")
            .field("description", &self.description)
            .field("input_schema", &self.input_schema)
            .field("providers", &self.providers)
            .finish_non_exhaustive()
    }
}

impl CodeTool {
    // Rust port: a thrown `Error` is `Err(message)`.
    pub async fn execute(&self, input: CodeInput) -> Result<CodeOutput, String> {
        run_code(
            &input.code,
            self.executor.as_ref(),
            self.providers.clone(),
            None,
        )
        .await
    }
}

pub fn create_code_tool(options: CreateCodeToolOptions) -> CodeTool {
    let providers = normalize_providers(&options.tools);

    // Build type block and resolved providers for each provider.
    let mut type_blocks: Vec<String> = Vec::new();
    let mut resolved_providers: Vec<ResolvedProvider> = Vec::new();

    for provider in &providers {
        let name = provider
            .name
            .clone()
            .unwrap_or_else(|| "codemode".to_string());
        let filtered = filter_tools(&provider.tools);
        // `??` keeps an empty string; the `filter(Boolean)` below drops it.
        let types = provider
            .types
            .clone()
            .unwrap_or_else(|| generate_types(&filtered, &name));
        type_blocks.push(types);
        resolved_providers.push(ResolvedProvider {
            name,
            fns: extract_fns(&filtered),
            prelude: None,
        });
    }

    let type_block = type_blocks
        .iter()
        .filter(|block| !block.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");

    let executor = options.executor;

    // Rust port: `replace` with a string pattern and replacement is
    // `replace_first`, which follows JavaScript's `$` substitution rules.
    let description = replace_first(
        options
            .description
            .as_deref()
            .unwrap_or(DEFAULT_DESCRIPTION),
        "{{types}}",
        &type_block,
    );

    CodeTool {
        description,
        input_schema: code_schema(),
        executor,
        providers: resolved_providers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor_types::{BoxFuture, ExecuteOptions, ExecuteResult, tool_fn};
    use crate::tool_types::ToolDescriptor;
    use serde_json::json;
    use std::sync::Mutex;

    type Hook =
        Arc<dyn Fn(Vec<ResolvedProvider>) -> BoxFuture<'static, ExecuteResult> + Send + Sync>;

    struct Call {
        code: String,
        fn_names: Vec<String>,
        providers: Vec<ResolvedProvider>,
    }

    /// Rust port: stands in for `createMockExecutor`, a mock executor that
    /// records calls and returns a configurable result. `hook`, when set,
    /// runs instead of returning `result`, for the tests that call the fns.
    struct MockExecutor {
        result: ExecuteResult,
        hook: Option<Hook>,
        calls: Mutex<Vec<Call>>,
    }

    impl Executor for MockExecutor {
        fn execute<'a>(
            &'a self,
            code: &'a str,
            providers: Vec<ResolvedProvider>,
            _options: Option<ExecuteOptions>,
        ) -> BoxFuture<'a, ExecuteResult> {
            let fn_names = providers
                .iter()
                .flat_map(|p| p.fns.keys().cloned())
                .collect();
            self.calls.lock().unwrap().push(Call {
                code: code.to_string(),
                fn_names,
                providers: providers.clone(),
            });
            match &self.hook {
                Some(hook) => hook(providers),
                None => {
                    let result = self.result.clone();
                    Box::pin(async move { result })
                }
            }
        }
    }

    fn mock_executor(result: ExecuteResult) -> Arc<MockExecutor> {
        Arc::new(MockExecutor {
            result,
            hook: None,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn ok_result() -> ExecuteResult {
        ExecuteResult {
            result: Some(json!("ok")),
            ..Default::default()
        }
    }

    fn hooked_executor(hook: Hook) -> Arc<MockExecutor> {
        Arc::new(MockExecutor {
            result: ExecuteResult::default(),
            hook: Some(hook),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn null_result_executor() -> Arc<MockExecutor> {
        mock_executor(ExecuteResult {
            result: Some(Value::Null),
            ..Default::default()
        })
    }

    fn tool(description: &str, input_schema: Value, execute: Option<ToolFn>) -> ToolDescriptor {
        ToolDescriptor {
            description: Some(description.to_string()),
            input_schema,
            output_schema: None,
            execute,
            needs_approval: false,
        }
    }

    fn tools_of(entries: Vec<(&str, ToolDescriptor)>) -> ToolDescriptors {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    fn object_schema(props: Value, required: &[&str]) -> Value {
        json!({ "type": "object", "properties": props, "required": required })
    }

    fn returning(value: Value) -> Option<ToolFn> {
        Some(tool_fn(move |_| {
            let value = value.clone();
            async move { Ok(value) }
        }))
    }

    fn standard_tools() -> ToolDescriptors {
        tools_of(vec![
            (
                "getWeather",
                tool(
                    "Get weather for a location",
                    object_schema(json!({ "location": { "type": "string" } }), &["location"]),
                    returning(json!({ "temp": 72 })),
                ),
            ),
            (
                "searchWeb",
                tool(
                    "Search the web",
                    object_schema(json!({ "query": { "type": "string" } }), &["query"]),
                    returning(json!({ "results": [] })),
                ),
            ),
        ])
    }

    fn options(
        tools: impl Into<crate::shared::CodeTools>,
        executor: Arc<MockExecutor>,
        description: Option<&str>,
    ) -> CreateCodeToolOptions {
        CreateCodeToolOptions {
            tools: tools.into(),
            executor,
            description: description.map(str::to_string),
        }
    }

    fn input(code: &str) -> CodeInput {
        CodeInput {
            code: code.to_string(),
        }
    }

    fn fn_names(executor: &MockExecutor) -> Vec<String> {
        executor.calls.lock().unwrap()[0].fn_names.clone()
    }

    mod create_code_tool {
        use super::*;

        #[test]
        fn should_return_a_tool_with_correct_structure() {
            let executor = mock_executor(ok_result());
            let code_tool = create_code_tool(options(standard_tools(), executor, None));

            // Rust port: `toBeDefined` on `execute` is the method existing;
            // the input schema is what the AI SDK tool carries besides.
            assert!(!code_tool.description.is_empty());
            assert_eq!(code_tool.input_schema, code_schema());
        }

        #[test]
        fn should_include_tool_names_in_the_description() {
            let code_tool =
                create_code_tool(options(standard_tools(), mock_executor(ok_result()), None));

            assert!(code_tool.description.contains("getWeather"));
            assert!(code_tool.description.contains("searchWeb"));
        }

        #[test]
        fn should_include_generated_types_in_the_description() {
            let code_tool =
                create_code_tool(options(standard_tools(), mock_executor(ok_result()), None));

            // Should contain the generated TypeScript type names
            assert!(code_tool.description.contains("GetWeatherInput"));
            assert!(code_tool.description.contains("SearchWebInput"));
            assert!(code_tool.description.contains("declare const codemode"));
        }

        #[test]
        fn should_support_custom_description_with_types_placeholder() {
            let code_tool = create_code_tool(options(
                standard_tools(),
                mock_executor(ok_result()),
                Some("Custom prefix.\n\n{{types}}\n\nCustom suffix."),
            ));

            assert!(code_tool.description.contains("Custom prefix."));
            assert!(code_tool.description.contains("Custom suffix."));
            assert!(code_tool.description.contains("getWeather"));
        }

        #[tokio::test]
        async fn should_pass_code_and_extracted_fns_to_executor() {
            let executor = mock_executor(ok_result());
            let code_tool = create_code_tool(options(standard_tools(), executor.clone(), None));

            code_tool
                .execute(input(
                    "async () => codemode.getWeather({ location: 'NYC' })",
                ))
                .await
                .unwrap();

            let calls = executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].code,
                "async () => codemode.getWeather({ location: 'NYC' })"
            );
            assert!(calls[0].fn_names.contains(&"getWeather".to_string()));
            assert!(calls[0].fn_names.contains(&"searchWeb".to_string()));
        }

        #[tokio::test]
        async fn should_extract_working_execute_functions_from_tools() {
            let seen: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_in = seen.clone();
            let test_tools = tools_of(vec![(
                "myTool",
                tool(
                    "Test",
                    object_schema(json!({ "x": { "type": "number" } }), &["x"]),
                    Some(tool_fn(move |args| {
                        seen_in.lock().unwrap().push(args);
                        async { Ok(json!({ "temp": 99 })) }
                    })),
                ),
            )]);

            let executor = hooked_executor(Arc::new(|providers| {
                Box::pin(async move {
                    let result = providers[0].fns["myTool"](vec![json!({ "x": 42 })]).await;
                    ExecuteResult {
                        result: result.ok(),
                        ..Default::default()
                    }
                })
            }));

            let code_tool = create_code_tool(options(test_tools, executor.clone(), None));
            code_tool.execute(input("async () => null")).await.unwrap();

            assert_eq!(*seen.lock().unwrap(), vec![vec![json!({ "x": 42 })]]);
            assert!(
                executor.calls.lock().unwrap()[0].providers[0]
                    .fns
                    .contains_key("myTool")
            );
        }

        #[tokio::test]
        async fn should_skip_tools_without_execute_functions() {
            let test_tools = tools_of(vec![
                (
                    "withExecute",
                    tool(
                        "Has execute",
                        object_schema(json!({}), &[]),
                        returning(json!({})),
                    ),
                ),
                (
                    "withoutExecute",
                    tool("No execute", object_schema(json!({}), &[]), None),
                ),
            ]);

            let executor = null_result_executor();
            let code_tool = create_code_tool(options(test_tools, executor.clone(), None));
            code_tool.execute(input("async () => null")).await.unwrap();

            let names = fn_names(&executor);
            assert!(names.contains(&"withExecute".to_string()));
            assert!(!names.contains(&"withoutExecute".to_string()));
        }

        #[tokio::test]
        async fn should_exclude_tools_with_needs_approval_true_from_fns_and_description() {
            let mut dangerous = tool(
                "Dangerous tool",
                object_schema(json!({}), &[]),
                returning(json!({ "deleted": true })),
            );
            dangerous.needs_approval = true;
            let test_tools = tools_of(vec![
                (
                    "safeTool",
                    tool(
                        "Safe tool",
                        object_schema(json!({}), &[]),
                        returning(json!({ "ok": true })),
                    ),
                ),
                ("dangerousTool", dangerous),
            ]);

            let executor = null_result_executor();
            let code_tool = create_code_tool(options(test_tools, executor.clone(), None));

            assert!(code_tool.description.contains("safeTool"));
            assert!(!code_tool.description.contains("dangerousTool"));

            code_tool.execute(input("async () => null")).await.unwrap();

            let names = fn_names(&executor);
            assert!(names.contains(&"safeTool".to_string()));
            assert!(!names.contains(&"dangerousTool".to_string()));
        }

        #[tokio::test]
        async fn should_exclude_tools_with_needs_approval_as_a_function() {
            // Rust port: `needsApproval: async () => true` becomes
            // `needs_approval: true`, the bool that stands in for both forms.
            let mut approval_fn = tool(
                "Approval fn",
                object_schema(json!({}), &[]),
                returning(json!({})),
            );
            approval_fn.needs_approval = true;
            let test_tools = tools_of(vec![
                (
                    "normalTool",
                    tool(
                        "Normal",
                        object_schema(json!({}), &[]),
                        returning(json!({})),
                    ),
                ),
                ("approvalFnTool", approval_fn),
            ]);

            let executor = null_result_executor();
            let code_tool = create_code_tool(options(test_tools, executor.clone(), None));

            assert!(!code_tool.description.contains("approvalFnTool"));

            code_tool.execute(input("async () => null")).await.unwrap();

            let names = fn_names(&executor);
            assert!(names.contains(&"normalTool".to_string()));
            assert!(!names.contains(&"approvalFnTool".to_string()));
        }

        #[tokio::test]
        async fn should_keep_tools_with_needs_approval_false() {
            let mut explicitly_safe = tool(
                "Explicitly safe",
                object_schema(json!({}), &[]),
                returning(json!({ "ok": true })),
            );
            explicitly_safe.needs_approval = false;
            let test_tools = tools_of(vec![("explicitlySafeTool", explicitly_safe)]);

            let executor = null_result_executor();
            let code_tool = create_code_tool(options(test_tools, executor.clone(), None));

            assert!(code_tool.description.contains("explicitlySafeTool"));

            code_tool.execute(input("async () => null")).await.unwrap();

            assert!(fn_names(&executor).contains(&"explicitlySafeTool".to_string()));
        }

        #[tokio::test]
        async fn should_return_result_logs_on_success() {
            let executor = mock_executor(ExecuteResult {
                result: Some(json!({ "answer": 42 })),
                logs: Some(vec!["hello".into(), "world".into()]),
                ..Default::default()
            });
            let code_tool = create_code_tool(options(standard_tools(), executor, None));

            let output = code_tool.execute(input("async () => 42")).await.unwrap();

            assert_eq!(
                output,
                CodeOutput {
                    result: Some(json!({ "answer": 42 })),
                    logs: Some(vec!["hello".into(), "world".into()]),
                }
            );
        }

        #[tokio::test]
        async fn should_throw_when_executor_returns_error() {
            let executor = mock_executor(ExecuteResult {
                result: None,
                error: Some("execution failed".into()),
                logs: None,
            });
            let code_tool = create_code_tool(options(standard_tools(), executor, None));

            let error = code_tool
                .execute(input("async () => null"))
                .await
                .unwrap_err();
            assert!(error.contains("Code execution failed: execution failed"));
        }

        #[tokio::test]
        async fn should_include_console_output_in_error_message_when_logs_present() {
            let executor = mock_executor(ExecuteResult {
                result: None,
                error: Some("runtime error".into()),
                logs: Some(vec![
                    "debug info".into(),
                    "[error] something went wrong".into(),
                ]),
            });
            let code_tool = create_code_tool(options(standard_tools(), executor, None));

            let error = code_tool
                .execute(input("async () => null"))
                .await
                .unwrap_err();
            assert!(error.contains("Console output:"));
        }

        #[tokio::test]
        async fn should_include_logs_in_successful_output() {
            let executor = mock_executor(ExecuteResult {
                result: Some(json!("ok")),
                logs: Some(vec!["log line 1".into(), "log line 2".into()]),
                ..Default::default()
            });
            let code_tool = create_code_tool(options(standard_tools(), executor, None));

            let output = code_tool.execute(input("async () => 'ok'")).await.unwrap();

            assert_eq!(
                output.logs,
                Some(vec!["log line 1".to_string(), "log line 2".to_string()])
            );
        }

        mod code_normalization {
            use super::*;

            /// The code the executor was given for `code`.
            async fn normalized(code: &str) -> String {
                let executor = mock_executor(ok_result());
                let code_tool = create_code_tool(options(standard_tools(), executor.clone(), None));
                code_tool.execute(input(code)).await.unwrap();
                let calls = executor.calls.lock().unwrap();
                calls[0].code.clone()
            }

            #[tokio::test]
            async fn should_pass_arrow_functions_through_unchanged() {
                assert_eq!(
                    normalized("async () => { return 42; }").await,
                    "async () => { return 42; }"
                );
            }

            #[tokio::test]
            async fn should_splice_return_into_last_expression_in_named_function_then_call_pattern()
            {
                let code = "const fn = async () => { return 42; };\nfn().catch(console.error);";
                let out = normalized(code).await;

                // AST normalization wraps the last expression in return(...)
                assert!(out.contains("async () => {"));
                assert!(out.contains("return (fn().catch(console.error))"));
            }

            #[tokio::test]
            async fn should_not_prepend_return_to_declarations_on_last_line() {
                let out = normalized("const x = 1;\nconst y = 2;").await;

                assert!(out.contains("async () => {"));
                assert!(!out.contains("return const"));
            }

            #[tokio::test]
            async fn should_not_prepend_return_to_control_flow_on_last_line() {
                let out =
                    normalized("const items = [];\nif (items.length === 0) { return null; }").await;

                assert!(out.contains("async () => {"));
                assert!(!out.contains("return if"));
            }

            #[tokio::test]
            async fn should_not_prepend_return_when_last_line_already_has_return() {
                let code = "const r = await codemode.getWeather({ location: \"NYC\" });\nreturn r;";
                let out = normalized(code).await;

                assert!(out.contains("async () => {"));
                assert!(out.contains("return r;"));
                assert!(!out.contains("return return"));
            }

            #[tokio::test]
            async fn should_drop_redundant_parentheses_around_arrow_functions() {
                // The arrow node's range excludes the parentheses; callers re-wrap it
                assert_eq!(
                    normalized("(async () => { return 42; })").await,
                    "async () => { return 42; }"
                );
            }

            #[tokio::test]
            async fn should_handle_template_literals_with_backticks_in_code() {
                let code = "async () => { return `hello ${\"world\"}`; }";
                assert_eq!(normalized(code).await, code);
            }

            #[tokio::test]
            async fn should_wrap_syntax_errors_as_fallback() {
                let code = "this is not valid javascript @#$";
                let out = normalized(code).await;

                // Falls back to wrapping in async arrow
                assert!(out.contains("async () => {"));
                assert!(out.contains(code));
            }

            #[tokio::test]
            async fn should_return_empty_async_arrow_for_empty_whitespace_input() {
                assert_eq!(normalized("   ").await, "async () => {}");
            }
        }

        #[tokio::test]
        async fn should_resolve_named_providers_without_dispatch_flags() {
            let test_tools = tools_of(vec![(
                "writeFile",
                tool(
                    "Write a file",
                    object_schema(
                        json!({ "path": { "type": "string" }, "content": { "type": "string" } }),
                        &["path", "content"],
                    ),
                    returning(json!({ "ok": true })),
                ),
            )]);

            let executor = null_result_executor();
            let code_tool = create_code_tool(options(
                vec![ToolProvider {
                    name: Some("state".into()),
                    tools: test_tools,
                    types: None,
                }],
                executor.clone(),
                None,
            ));
            code_tool.execute(input("async () => null")).await.unwrap();

            // Rust port: `toEqual` with `expect.any(Function)` becomes the
            // name, the fn names and the absent prelude.
            let calls = executor.calls.lock().unwrap();
            let provider = &calls[0].providers[0];
            assert_eq!(provider.name, "state");
            assert_eq!(
                provider.fns.keys().cloned().collect::<Vec<_>>(),
                vec!["writeFile".to_string()]
            );
            assert_eq!(provider.prelude, None);
        }

        #[tokio::test]
        async fn should_preserve_closure_state_across_multiple_calls() {
            let counter = Arc::new(Mutex::new(0));
            let counter_in = counter.clone();
            let test_tools = tools_of(vec![(
                "increment",
                tool(
                    "Increment counter",
                    object_schema(json!({}), &[]),
                    Some(tool_fn(move |_| {
                        let count = {
                            let mut c = counter_in.lock().unwrap();
                            *c += 1;
                            *c
                        };
                        async move { Ok(json!({ "count": count })) }
                    })),
                ),
            )]);

            let executor = hooked_executor(Arc::new(|providers| {
                Box::pin(async move {
                    let result = providers[0].fns["increment"](vec![json!({})]).await;
                    ExecuteResult {
                        result: result.ok(),
                        ..Default::default()
                    }
                })
            }));

            let code_tool = create_code_tool(options(test_tools, executor, None));

            let r1 = code_tool.execute(input("call1")).await.unwrap();
            let r2 = code_tool.execute(input("call2")).await.unwrap();

            assert_eq!(r1.result, Some(json!({ "count": 1 })));
            assert_eq!(r2.result, Some(json!({ "count": 2 })));
            assert_eq!(*counter.lock().unwrap(), 2);
        }
    }

    // Rust port: extra tests (not in tool.test.ts)

    /// The fn of a tool resolved from `schema`, with the args it received.
    fn resolved_fn(schema: Value) -> (ToolFn, Arc<Mutex<Vec<Vec<Value>>>>) {
        let seen: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        let tools = tools_of(vec![(
            "t",
            tool(
                "T",
                schema,
                Some(tool_fn(move |args| {
                    seen_in.lock().unwrap().push(args);
                    async { Ok(json!("ran")) }
                })),
            ),
        )]);
        let provider = resolve_provider(&ai_tools(tools));
        (provider.fns["t"].clone(), seen)
    }

    fn x_number_schema() -> Value {
        object_schema(json!({ "x": { "type": "number" } }), &["x"])
    }

    #[tokio::test]
    async fn validation_passes_a_valid_input_through() {
        let (f, seen) = resolved_fn(x_number_schema());
        assert_eq!(f(vec![json!({ "x": 1 })]).await, Ok(json!("ran")));
        assert_eq!(*seen.lock().unwrap(), vec![vec![json!({ "x": 1 })]]);
    }

    #[tokio::test]
    async fn validation_fails_with_the_type_validation_error_message() {
        let (f, seen) = resolved_fn(x_number_schema());
        let error = f(vec![json!({ "x": "no" })]).await.unwrap_err();
        assert_eq!(
            error,
            "Type validation failed: Value: {\"x\":\"no\"}.\nError message: \"no\" is not of type \"number\""
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn validation_joins_several_errors() {
        let (f, _) = resolved_fn(object_schema(
            json!({ "a": { "type": "string" }, "b": { "type": "string" } }),
            &["a", "b"],
        ));
        let error = f(vec![json!({ "a": 1, "b": 2 })]).await.unwrap_err();
        assert!(
            error.starts_with("Type validation failed: Value: {\"a\":1,\"b\":2}.\nError message: ")
        );
        assert!(error.contains("1 is not of type \"string\"; 2 is not of type \"string\""));
    }

    #[tokio::test]
    async fn a_missing_first_argument_is_validated_as_null() {
        let (f, seen) = resolved_fn(x_number_schema());
        let error = f(vec![]).await.unwrap_err();
        assert!(error.starts_with("Type validation failed: Value: null.\nError message: "));
        assert!(seen.lock().unwrap().is_empty());

        // A schema that allows null runs execute with that null.
        let (f, seen) = resolved_fn(json!({ "type": "null" }));
        assert_eq!(f(vec![]).await, Ok(json!("ran")));
        assert_eq!(*seen.lock().unwrap(), vec![vec![Value::Null]]);
    }

    #[tokio::test]
    async fn a_validated_call_passes_only_the_first_argument_on() {
        let (f, seen) = resolved_fn(x_number_schema());
        f(vec![json!({ "x": 1 }), json!("extra")]).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![vec![json!({ "x": 1 })]]);
    }

    #[tokio::test]
    async fn validation_is_skipped_without_a_schema() {
        let (f, seen) = resolved_fn(Value::Null);
        assert_eq!(f(vec![json!("anything"), json!(2)]).await, Ok(json!("ran")));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![vec![json!("anything"), json!(2)]]
        );
    }

    #[tokio::test]
    async fn validation_is_skipped_for_a_schema_that_does_not_compile() {
        for schema in [
            json!("not a schema"),
            json!({ "type": 42 }),
            json!({ "$ref": "https://example.com/schema.json" }),
            json!({ "$ref": "file:///no/such/schema.json" }),
        ] {
            let (f, seen) = resolved_fn(schema);
            assert_eq!(f(vec![json!(1)]).await, Ok(json!("ran")));
            assert_eq!(*seen.lock().unwrap(), vec![vec![json!(1)]]);
        }
    }

    #[tokio::test]
    async fn validation_follows_the_draft_the_schema_names() {
        let (f, _) = resolved_fn(json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": { "n": { "type": "integer", "minimum": 1 } },
            "additionalProperties": false
        }));
        assert!(f(vec![json!({ "n": 1 })]).await.is_ok());
        assert!(f(vec![json!({ "n": 0 })]).await.is_err());
        assert!(f(vec![json!({ "n": 1, "other": true })]).await.is_err());
    }

    #[test]
    fn extract_fns_skips_tools_without_execute() {
        let tools = tools_of(vec![
            ("a", tool("A", Value::Null, returning(json!(1)))),
            ("b", tool("B", Value::Null, None)),
        ]);
        let fns = extract_fns(&tools);
        assert_eq!(fns.keys().collect::<Vec<_>>(), vec!["a"]);
    }

    #[test]
    fn ai_tools_wraps_tools_in_an_unnamed_provider() {
        let provider = ai_tools(standard_tools());
        assert_eq!(provider.name, None);
        assert_eq!(provider.types, None);
        assert_eq!(
            provider.tools.keys().collect::<Vec<_>>(),
            vec!["getWeather", "searchWeb"]
        );
    }

    #[test]
    fn resolve_provider_names_filters_and_wraps() {
        let mut hidden = tool("Hidden", Value::Null, returning(json!(1)));
        hidden.needs_approval = true;
        let provider = ToolProvider {
            name: Some("ns".into()),
            tools: tools_of(vec![
                ("shown", tool("Shown", Value::Null, returning(json!(1)))),
                ("hidden", hidden),
            ]),
            types: None,
        };
        let resolved = resolve_provider(&provider);
        assert_eq!(resolved.name, "ns");
        assert_eq!(resolved.fns.keys().collect::<Vec<_>>(), vec!["shown"]);
        assert_eq!(
            resolve_provider(&ai_tools(IndexMap::new())).name,
            "codemode"
        );
    }

    #[test]
    fn the_code_tool_has_the_code_input_schema() {
        let code_tool =
            create_code_tool(options(standard_tools(), mock_executor(ok_result()), None));
        assert_eq!(
            code_tool.input_schema,
            json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "JavaScript async arrow function to execute"
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            })
        );
    }

    #[test]
    fn the_default_description_is_used_when_none_is_given() {
        let code_tool =
            create_code_tool(options(IndexMap::new(), mock_executor(ok_result()), None));
        assert!(code_tool.description.starts_with("Execute code to achieve a goal.\n\nAvailable:\ndeclare const codemode: {}\n\nWrite an async"));
    }

    #[test]
    fn dollar_patterns_in_a_type_block_are_substituted_like_javascript() {
        let provider = ToolProvider {
            name: None,
            tools: IndexMap::new(),
            types: Some("A $& B $$ C $` D $' E $1".into()),
        };
        let code_tool = create_code_tool(options(
            vec![provider],
            mock_executor(ok_result()),
            Some("[{{types}}]"),
        ));
        // Node: "[{{types}}]".replace("{{types}}", "A $& B $$ C $` D $' E $1")
        assert_eq!(code_tool.description, "[A {{types}} B $ C [ D ] E $1]");
    }

    #[test]
    fn only_the_first_placeholder_is_replaced() {
        let provider = ToolProvider {
            name: None,
            tools: IndexMap::new(),
            types: Some("T".into()),
        };
        let code_tool = create_code_tool(options(
            vec![provider],
            mock_executor(ok_result()),
            Some("{{types}} and {{types}}"),
        ));
        assert_eq!(code_tool.description, "T and {{types}}");
    }

    #[test]
    fn a_description_without_the_placeholder_is_kept() {
        let code_tool = create_code_tool(options(
            standard_tools(),
            mock_executor(ok_result()),
            Some("Just text."),
        ));
        assert_eq!(code_tool.description, "Just text.");
    }

    #[test]
    fn an_empty_types_string_is_dropped_from_the_type_blocks() {
        let providers = vec![
            ToolProvider {
                name: Some("a".into()),
                tools: IndexMap::new(),
                types: Some("declare const a: {}".into()),
            },
            ToolProvider {
                name: Some("empty".into()),
                tools: standard_tools(),
                types: Some(String::new()),
            },
            ToolProvider {
                name: Some("b".into()),
                tools: IndexMap::new(),
                types: Some("declare const b: {}".into()),
            },
        ];
        let code_tool = create_code_tool(options(
            providers,
            mock_executor(ok_result()),
            Some("<{{types}}>"),
        ));
        assert_eq!(
            code_tool.description,
            "<declare const a: {}\n\ndeclare const b: {}>"
        );
    }

    #[test]
    fn types_default_to_generated_ones_per_provider_namespace() {
        let providers = vec![
            ToolProvider {
                name: Some("one".into()),
                tools: standard_tools(),
                types: None,
            },
            ToolProvider {
                name: None,
                tools: standard_tools(),
                types: None,
            },
        ];
        let code_tool = create_code_tool(options(
            providers,
            mock_executor(ok_result()),
            Some("{{types}}"),
        ));
        assert!(code_tool.description.contains("declare const one: {"));
        assert!(code_tool.description.contains("}\n\ntype GetWeatherInput"));
        assert!(code_tool.description.contains("declare const codemode: {"));
    }

    #[test]
    fn an_empty_description_stays_empty() {
        let code_tool = create_code_tool(options(
            standard_tools(),
            mock_executor(ok_result()),
            Some(""),
        ));
        assert_eq!(code_tool.description, "");
    }

    #[test]
    fn code_tool_debug_names_the_description() {
        let code_tool = create_code_tool(options(
            IndexMap::new(),
            mock_executor(ok_result()),
            Some("D"),
        ));
        assert!(format!("{code_tool:?}").contains("description: \"D\""));
    }
}
