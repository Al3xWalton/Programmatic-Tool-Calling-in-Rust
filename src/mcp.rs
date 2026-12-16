//! Port of packages/codemode/src/mcp.ts (codemode 0.5.9, 4d40001), the shared
//! utilities and `codeMcpServer`.
//!
//! `code_mcp_server` wraps an MCP server so that a model sees a single `code`
//! tool, whose JavaScript calls every upstream tool as `codemode.<tool>()`.
//! `openApiMcpServer` is not ported yet.

use std::any::Any;
use std::fmt::Display;
use std::sync::Arc;

use indexmap::IndexMap;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ContentBlock, ErrorData, Implementation, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RunningService};
use rmcp::{ClientHandler, RoleClient, RoleServer, ServiceExt};
use serde_json::{Map, Value, json};

use crate::executor_types::{Executor, ResolvedProvider, ToolFn, tool_fn};
use crate::js::{json_stringify, json_stringify_pretty, replace_first};
use crate::json_schema_types::{
    JsonSchemaToolDescriptor, JsonSchemaToolDescriptors, generate_types_from_json_schema,
};
use crate::truncate::{TruncateOptions, truncate_result};
use crate::utils::sanitize_tool_name;

// -- Shared utilities --

/// Character budget for a tool response (~6,000 tokens).
const MAX_RESPONSE_CHARS: usize = 24_000;

/// `s.length`: the length in UTF-16 code units.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Model-facing text for a sandbox or executor result. Strings are clipped to
/// the budget; structured values are truncated structurally (largest values
/// first) so the text stays valid JSON. The budget applies to the emitted text:
/// pretty-printed when that still fits, compact otherwise.
// Rust port: `content` is `Option<&Value>`; `None` is JavaScript `undefined`,
// which `JSON.stringify` turns into `undefined`, so the text is "undefined".
pub fn response_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return "undefined".to_string();
    };
    let shaped = truncate_result(
        content,
        Some(&TruncateOptions {
            max_chars: Some(MAX_RESPONSE_CHARS),
            max_tokens: None,
        }),
    );
    if let Value::String(s) = shaped.as_ref() {
        return s.clone();
    }
    let pretty = json_stringify_pretty(&shaped);
    if utf16_len(&pretty) <= MAX_RESPONSE_CHARS {
        pretty
    } else {
        json_stringify(&shaped)
    }
}

// Rust port: the TypeScript `error instanceof Error ? error.message :
// String(error)`; every Rust error here is displayed with its message.
fn format_error(error: &impl Display) -> String {
    error.to_string()
}

/// Unwrap an MCP CallToolResult so sandbox code sees plain values,
/// consistent with how createCodeTool exposes tool results.
///
/// Priority:
/// 1. Compat `toolResult` → return directly
/// 2. `isError` → throw so sandbox gets a proper exception
/// 3. `structuredContent` → authoritative typed value when present
/// 4. All-text content → JSON.parse or raw string
/// 5. Mixed content (text + images/audio/resources) → return as-is,
///    since binary content has no clean plain-value representation
// Rust port: step 1 is not applicable. `toolResult` is the old
// (protocol 2024-10-07) result shape that the TypeScript SDK's client
// still accepts; rmcp's `CallToolResult` has no such field.
// Rust port: `serde_json::from_str` stands in for `JSON.parse`. They differ on
// numbers outside the f64 range: `1e400` is `Infinity` in JavaScript, but
// serde_json rejects it, so the text comes back as a string; and a huge
// integer that fits a u64 keeps every digit here where JavaScript rounds it
// to a double. Nesting deeper than 128 levels also fails in serde_json.
// Rust port: `structuredContent != null` is `Some(v)` with `v` not `null`.
// Rust port: step 5 returns the result as a JSON Value, as the SDK would have
// parsed it off the wire; fields rmcp left unset (`isError`, `_meta`) are
// omitted, but `resultType` shows when the server sent one.
pub fn unwrap_mcp_result(result: &CallToolResult) -> Result<Value, String> {
    if result.is_error == Some(true) {
        let texts: Vec<&str> = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
            .collect();
        let msg = texts.join("\n");
        return Err(if msg.is_empty() {
            "Tool call failed".to_string()
        } else {
            msg
        });
    }

    if let Some(structured) = result.structured_content.as_ref()
        && !structured.is_null()
    {
        return Ok(structured.clone());
    }

    let all_text =
        !result.content.is_empty() && result.content.iter().all(|c| c.as_text().is_some());
    if all_text {
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)));
    }

    serde_json::to_value(result).map_err(|e| format_error(&e))
}

// -- codeMcpServer --

const CODE_DESCRIPTION: &str = "Execute code to achieve a goal.

Available:
{{types}}

Write an async arrow function in JavaScript that returns the result.
Do NOT use TypeScript syntax — no type annotations, interfaces, or generics.
Do NOT define named functions then call them — just write the arrow function body directly.

{{example}}";

/// Options for `code_mcp_server`.
///
/// Wrap an existing MCP server with a single codemode `code` tool.
///
/// Connects to the upstream server via in-memory transport, discovers its
/// tools, and returns a new MCP server with a `code` tool that exposes
/// all upstream tools as typed methods.
// Rust port: `server` is any rmcp `ServerHandler`: that is rmcp's trait for
// "an MCP server", the counterpart of the SDK's `McpServer`. It must be
// `Send + Sync + 'static` because rmcp runs it on a spawned task.
pub struct CodeMcpServerOptions<S> {
    pub server: S,
    pub executor: Arc<dyn Executor>,
    /// Custom tool description. Use `{{types}}` as a placeholder for the
    /// auto-generated type definitions and `{{example}}` for the example snippet.
    /// Falls back to a generic default when omitted.
    pub description: Option<String>,
}

/// The server `code_mcp_server` returns: it serves one tool, `code`, and
/// owns the upstream connection the tool calls through.
pub struct CodeMcpServer {
    code_tool: Tool,
    executor: Arc<dyn Executor>,
    fns: IndexMap<String, ToolFn>,
    // Rust port: dropping an rmcp service closes its connection, so what must
    // stay alive for the server's life is kept here (the upstream service,
    // when `code_mcp_server` started it). The client lives in `fns`.
    keep_alive: Vec<Box<dyn Any + Send + Sync>>,
}

/// The `code` tool's input schema: what the MCP SDK emits for
/// `{ code: z.string().describe("JavaScript async arrow function to execute") }`.
// Rust port: the SDK 1.32.2's draft-07 output, as zod 4's `toJSONSchema`
// produces it (checked against the 1.29 SDK with zod 3.25's v4 build).
fn code_input_schema() -> Map<String, Value> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {
            "code": {
                "description": "JavaScript async arrow function to execute",
                "type": "string"
            }
        },
        "required": ["code"]
    });
    match schema {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Wrap an existing MCP server with a single codemode `code` tool.
// Rust port: the SDK's `InMemoryTransport.createLinkedPair()` becomes a
// `tokio::io::duplex` pair, which rmcp turns into a transport. The upstream
// server and the client must be started together: each waits for the other's
// handshake.
pub async fn code_mcp_server<S>(options: CodeMcpServerOptions<S>) -> Result<CodeMcpServer, String>
where
    S: ServerHandler,
{
    let CodeMcpServerOptions {
        server,
        executor,
        description,
    } = options;
    let (client_transport, server_transport) = tokio::io::duplex(1 << 20);

    // Rust port: the SDK's `CfWorkerJsonSchemaValidator` (it checks a tool's
    // structured output against its `outputSchema`) has no counterpart: rmcp
    // does not validate structured output, so a result that breaks its
    // schema is passed on as it is.
    let client_config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("codemode-proxy", "1.0.0"),
    );
    let (upstream, client) = tokio::try_join!(
        async {
            server
                .serve(server_transport)
                .await
                .map_err(|e| e.to_string())
        },
        async {
            client_config
                .serve(client_transport)
                .await
                .map_err(|e| e.to_string())
        },
    )?;

    let mut codemode = code_mcp_server_from_client(client, executor, description).await?;
    codemode.keep_alive.push(Box::new(upstream));
    Ok(codemode)
}

/// Build the `code` server from an MCP client that is already connected, such
/// as one for a server running as a separate process.
// Rust port: not in Code Mode, which always starts the upstream server in
// process. `code_mcp_server` calls this after it connects. The server keeps
// the client; the upstream's own connection is the caller's to keep alive.
pub async fn code_mcp_server_from_client<C>(
    client: RunningService<RoleClient, C>,
    executor: Arc<dyn Executor>,
    description: Option<String>,
) -> Result<CodeMcpServer, String>
where
    C: ClientHandler,
{
    let tools = client.list_all_tools().await.map_err(|e| e.to_string())?;

    // Build type hints
    let mut tool_descriptors = JsonSchemaToolDescriptors::new();
    for tool in &tools {
        tool_descriptors.insert(
            tool.name.to_string(),
            JsonSchemaToolDescriptor {
                description: tool.description.as_ref().map(|d| d.to_string()),
                input_schema: Value::Object((*tool.input_schema).clone()),
                output_schema: None,
            },
        );
    }
    let types = generate_types_from_json_schema(&tool_descriptors);

    // Build executor fns — each upstream tool is a direct method.
    // Unwrap MCP content wrappers so sandbox code sees plain values,
    // consistent with how createCodeTool returns results.
    // Rust port: the client is shared by every fn through an `Arc`.
    let client = Arc::new(client);
    let mut fns: IndexMap<String, ToolFn> = IndexMap::new();
    for tool in &tools {
        let tool_name = tool.name.to_string();
        let client = Arc::clone(&client);
        let name = tool_name.clone();
        fns.insert(
            tool_name,
            tool_fn(move |args: Vec<Value>| {
                let client = Arc::clone(&client);
                let name = name.clone();
                async move {
                    // `async (args) => ...` takes the first argument only.
                    // Rust port: the SDK validates `arguments` as an object
                    // and rejects anything else; an object is passed, an
                    // undefined or null first argument means no arguments,
                    // and any other value is an error naming the tool.
                    let mut request = CallToolRequestParams::new(name.clone());
                    match args.into_iter().next() {
                        None | Some(Value::Null) => {}
                        Some(Value::Object(arguments)) => {
                            request = request.with_arguments(arguments);
                        }
                        Some(_) => {
                            return Err(format!(
                                "Invalid arguments for tool {name}: expected an object"
                            ));
                        }
                    }
                    let result = client
                        .call_tool(request)
                        .await
                        .map_err(|e| format_error(&e))?;
                    unwrap_mcp_result(&result)
                }
            }),
        );
    }

    // Build example from first upstream tool with placeholder args
    let mut example = String::new();
    if let Some(first_tool) = tools.first() {
        // Rust port: `properties` that isn't an object counts as absent, and
        // a property that isn't an object has no `type`, as in JavaScript
        // (where a `null` property would throw).
        let mut parts: Vec<String> = Vec::new();
        if let Some(Value::Object(props)) = first_tool.input_schema.get("properties") {
            for (key, prop) in props {
                match prop.get("type").and_then(Value::as_str) {
                    Some("number" | "integer") => parts.push(format!("{key}: 0")),
                    Some("boolean") => parts.push(format!("{key}: true")),
                    _ => parts.push(format!("{key}: \"...\"")),
                }
            }
        }
        let args = if parts.is_empty() {
            "{}".to_string()
        } else {
            format!("{{ {} }}", parts.join(", "))
        };
        example = format!(
            "Example: async () => {{ const r = await codemode.{}({args}); return r; }}",
            sanitize_tool_name(&first_tool.name)
        );
    }

    let code_description = replace_first(
        &replace_first(
            description.as_deref().unwrap_or(CODE_DESCRIPTION),
            "{{types}}",
            &types,
        ),
        "{{example}}",
        &example,
    );

    let code_tool = Tool::new("code", code_description, code_input_schema());

    Ok(CodeMcpServer {
        code_tool,
        executor,
        fns,
        keep_alive: Vec::new(),
    })
}

impl CodeMcpServer {
    /// The `code` tool's handler.
    async fn run_code(&self, code: &str) -> CallToolResult {
        let providers = vec![ResolvedProvider {
            name: "codemode".to_string(),
            fns: self.fns.clone(),
            prelude: None,
        }];
        // Rust port: `Executor::execute` never fails, so the TypeScript
        // `catch` (which gives `Error: <message>`) has nothing to catch.
        let result = self.executor.execute(code, providers, None).await;
        match result.error.filter(|e| !e.is_empty()) {
            Some(error) => {
                CallToolResult::error(vec![ContentBlock::text(format!("Error: {error}"))])
            }
            None => CallToolResult::success(vec![ContentBlock::text(response_text(
                result.result.as_ref(),
            ))]),
        }
    }
}

impl ServerHandler for CodeMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("codemode", "1.0.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![
            self.code_tool.clone(),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name != "code" {
            return Err(ErrorData::invalid_params(
                format!("Tool {} not found", request.name),
                None,
            ));
        }
        // Rust port: the SDK validates the arguments against the zod schema
        // and answers an invalid-params error; a missing or non-string `code`
        // gets the same code here.
        let code = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("code"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    "Invalid arguments for tool code: code: expected string",
                    None,
                )
            })?;
        Ok(self.run_code(code).await.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_result(texts: &[&str]) -> CallToolResult {
        CallToolResult::success(texts.iter().map(|t| ContentBlock::text(*t)).collect())
    }

    mod response_text {
        use super::*;

        #[test]
        fn undefined_is_the_word_undefined() {
            assert_eq!(response_text(None), "undefined");
        }

        #[test]
        fn a_short_string_comes_back_as_is() {
            assert_eq!(response_text(Some(&json!("hi \"there\""))), "hi \"there\"");
        }

        #[test]
        fn a_value_is_pretty_printed_when_it_fits() {
            assert_eq!(
                response_text(Some(&json!({"a": [1, 2]}))),
                "{\n  \"a\": [\n    1,\n    2\n  ]\n}"
            );
        }

        #[test]
        fn a_value_too_big_to_pretty_print_is_compact() {
            // Compact: 1 + 2*6000 + 5999 + 1 = 18000 chars; pretty adds 6 per item.
            let value = Value::Array((0..6000).map(|_| json!(1)).collect());
            let compact = json_stringify(&value);
            assert!(utf16_len(&compact) <= MAX_RESPONSE_CHARS);
            assert!(utf16_len(&json_stringify_pretty(&value)) > MAX_RESPONSE_CHARS);
            assert_eq!(response_text(Some(&value)), compact);
        }
    }

    mod unwrap_mcp_result {
        use super::*;

        #[test]
        fn is_error_throws_the_joined_text() {
            let mut result = text_result(&["a", "b"]);
            result.is_error = Some(true);
            assert_eq!(unwrap_mcp_result(&result), Err("a\nb".to_string()));
        }

        #[test]
        fn is_error_without_text_says_tool_call_failed() {
            let mut result =
                CallToolResult::success(vec![ContentBlock::image("AAAA", "image/png")]);
            result.is_error = Some(true);
            assert_eq!(
                unwrap_mcp_result(&result),
                Err("Tool call failed".to_string())
            );
        }

        #[test]
        fn structured_content_wins_over_text() {
            let mut result = text_result(&["[1]"]);
            result.structured_content = Some(json!({"x": 1}));
            assert_eq!(unwrap_mcp_result(&result), Ok(json!({"x": 1})));
        }

        #[test]
        fn null_structured_content_is_ignored() {
            let mut result = text_result(&["[1]"]);
            result.structured_content = Some(Value::Null);
            assert_eq!(unwrap_mcp_result(&result), Ok(json!([1])));
        }

        #[test]
        fn all_text_is_parsed_as_json_or_kept_as_a_string() {
            assert_eq!(unwrap_mcp_result(&text_result(&["42"])), Ok(json!(42)));
            assert_eq!(
                unwrap_mcp_result(&text_result(&["hello"])),
                Ok(json!("hello"))
            );
            assert_eq!(
                unwrap_mcp_result(&text_result(&["1", "2"])),
                Ok(json!("1\n2"))
            );
            // JSON.parse("1e400") is Infinity; serde_json rejects it.
            assert_eq!(
                unwrap_mcp_result(&text_result(&["1e400"])),
                Ok(json!("1e400"))
            );
        }

        #[test]
        fn mixed_content_returns_the_whole_result() {
            let result = CallToolResult::success(vec![
                ContentBlock::text("t"),
                ContentBlock::image("AAAA", "image/png"),
            ]);
            let value = unwrap_mcp_result(&result).unwrap_or_default();
            let content = value["content"].as_array().cloned().unwrap_or_default();
            assert_eq!(content.len(), 2);
            assert_eq!(content[0]["type"], "text");
            assert_eq!(content[1]["type"], "image");
        }

        #[test]
        fn empty_content_returns_the_whole_result() {
            let value = unwrap_mcp_result(&CallToolResult::success(vec![])).unwrap_or_default();
            assert_eq!(value["content"], json!([]));
        }
    }

    // -- codeMcpServer tests --

    use crate::executor::{QuickJsExecutor, QuickJsExecutorOptions};
    use crate::js::number_to_string;

    const SCHEMA: &str = "http://json-schema.org/draft-07/schema#";

    struct TestTool {
        name: &'static str,
        description: &'static str,
        schema: Value,
        run: fn(&Value) -> CallToolResult,
    }

    /// The test file's upstream `McpServer`, as an rmcp handler.
    // Rust port: a `ServerHandler` with a table of tools stands in for the
    // SDK's `McpServer` and `registerTool`.
    struct Upstream {
        tools: Vec<TestTool>,
    }

    fn add_tool() -> TestTool {
        TestTool {
            name: "add",
            description: "Add two numbers",
            schema: json!({
                "$schema": SCHEMA, "type": "object",
                "properties": {
                    "a": {"description": "First number", "type": "number"},
                    "b": {"description": "Second number", "type": "number"}
                },
                "required": ["a", "b"]
            }),
            run: |args| {
                let sum = args["a"].as_f64().unwrap_or(0.0) + args["b"].as_f64().unwrap_or(0.0);
                text_result(&[&number_to_string(sum)])
            },
        }
    }

    fn greet_tool() -> TestTool {
        TestTool {
            name: "greet",
            description: "Generate a greeting",
            schema: json!({
                "$schema": SCHEMA, "type": "object",
                "properties": {"name": {"description": "Name to greet", "type": "string"}},
                "required": ["name"]
            }),
            run: |args| text_result(&[&format!("Hello, {}!", args["name"].as_str().unwrap_or(""))]),
        }
    }

    fn no_input() -> Value {
        json!({"$schema": SCHEMA, "type": "object", "properties": {}})
    }

    /// `createUpstreamServer()` plus the given extra tools.
    fn create_upstream_server(extra: Vec<TestTool>) -> Upstream {
        let mut tools = vec![add_tool(), greet_tool()];
        tools.extend(extra);
        Upstream { tools }
    }

    impl ServerHandler for Upstream {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(Implementation::new("test-tools", "1.0.0"))
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let tools = self
                .tools
                .iter()
                .map(|t| {
                    let schema = t.schema.as_object().cloned().unwrap_or_default();
                    Tool::new(t.name, t.description, schema)
                })
                .collect();
            Ok(ListToolsResult::with_all_items(tools))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let tool = self
                .tools
                .iter()
                .find(|t| t.name == request.name)
                .ok_or_else(|| {
                    ErrorData::invalid_params(format!("Tool {} not found", request.name), None)
                })?;
            let args = Value::Object(request.arguments.unwrap_or_default());
            Ok((tool.run)(&args).into())
        }
    }

    type TestClient = RunningService<RoleClient, ()>;

    /// `connectClient`: serve `server` over an in-memory pair and connect a
    /// client to it. The returned service must be kept alive.
    async fn connect_client<S: ServerHandler>(
        server: S,
    ) -> (TestClient, RunningService<RoleServer, S>) {
        let (client_transport, server_transport) = tokio::io::duplex(1 << 20);
        let (served, client) = tokio::try_join!(
            async {
                server
                    .serve(server_transport)
                    .await
                    .map_err(|e| e.to_string())
            },
            async { ().serve(client_transport).await.map_err(|e| e.to_string()) },
        )
        .unwrap_or_else(|e| panic!("connect failed: {e}"));
        (client, served)
    }

    fn executor() -> Arc<dyn Executor> {
        Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default()))
    }

    /// `codeMcpServer({ server, executor })`, then `connectClient` to it.
    async fn wrapped_client(
        upstream: Upstream,
    ) -> (TestClient, RunningService<RoleServer, CodeMcpServer>) {
        let wrapped = code_mcp_server(CodeMcpServerOptions {
            server: upstream,
            executor: executor(),
            description: None,
        })
        .await
        .unwrap_or_else(|e| panic!("code_mcp_server failed: {e}"));
        connect_client(wrapped).await
    }

    async fn call_code(client: &TestClient, code: &str) -> CallToolResult {
        let arguments = json!({"code": code})
            .as_object()
            .cloned()
            .unwrap_or_default();
        client
            .call_tool(CallToolRequestParams::new("code").with_arguments(arguments))
            .await
            .unwrap_or_else(|e| panic!("call failed: {e}"))
    }

    fn call_text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    fn extra_tool(
        name: &'static str,
        description: &'static str,
        run: fn(&Value) -> CallToolResult,
    ) -> TestTool {
        TestTool {
            name,
            description,
            schema: no_input(),
            run,
        }
    }

    mod code_mcp_server {
        use super::*;

        // Rust port: not ported: "should use the Workers-safe JSON schema
        // validator for the upstream client": it checks that the Workers
        // build picks `CfWorkerJsonSchemaValidator`; rmcp's client has no
        // schema validator (see `code_mcp_server`).

        #[tokio::test]
        async fn returns_a_tools_structured_content_not_its_text() {
            let stats = TestTool {
                name: "stats",
                description: "Return structured stats",
                schema: json!({
                    "$schema": SCHEMA, "type": "object",
                    "properties": {"values": {"type": "array", "items": {"type": "number"}}},
                    "required": ["values"]
                }),
                run: |args| {
                    let values: Vec<i64> = args["values"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_i64).collect())
                        .unwrap_or_default();
                    // The text is not JSON and differs from the structured value, so the
                    // result below can only have come from structuredContent.
                    let mut result = text_result(&["see structured content"]);
                    result.structured_content =
                        Some(json!({"count": values.len(), "total": values.iter().sum::<i64>()}));
                    result
                },
            };
            let (client, _served) = wrapped_client(create_upstream_server(vec![stats])).await;

            let result = call_code(
                &client,
                "async () => await codemode.stats({ values: [1, 2, 3] })",
            )
            .await;

            assert_ne!(result.is_error, Some(true));
            assert_eq!(
                serde_json::from_str::<Value>(&call_text(&result)).unwrap_or_default(),
                json!({"count": 3, "total": 6})
            );
        }

        #[tokio::test]
        async fn should_expose_a_single_code_tool() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let tools = client
                .list_all_tools()
                .await
                .unwrap_or_else(|e| panic!("list failed: {e}"));
            let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
            assert_eq!(names, vec!["code"]);
        }

        #[tokio::test]
        async fn code_tool_description_should_declare_codemode_with_add_and_greet_methods() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let tools = client
                .list_all_tools()
                .await
                .unwrap_or_else(|e| panic!("list failed: {e}"));

            // The snapshot in tests/__snapshots__/mcp.test.ts.snap.
            let expected = [
                "Execute code to achieve a goal.",
                "",
                "Available:",
                "type AddInput = {",
                "    /** First number */",
                "    a: number;",
                "    /** Second number */",
                "    b: number;",
                "}",
                "type AddOutput = unknown",
                "type GreetInput = {",
                "    /** Name to greet */",
                "    name: string;",
                "}",
                "type GreetOutput = unknown",
                "",
                "declare const codemode: {",
                "\t/**",
                "\t * Add two numbers",
                "\t * @param input.a - First number",
                "\t * @param input.b - Second number",
                "\t */",
                "\tadd: (input: AddInput) => Promise<AddOutput>;",
                "",
                "\t/**",
                "\t * Generate a greeting",
                "\t * @param input.name - Name to greet",
                "\t */",
                "\tgreet: (input: GreetInput) => Promise<GreetOutput>;",
                "}",
                "",
                "Write an async arrow function in JavaScript that returns the result.",
                "Do NOT use TypeScript syntax — no type annotations, interfaces, or generics.",
                "Do NOT define named functions then call them — just write the arrow function body directly.",
                "",
                "Example: async () => { const r = await codemode.add({ a: 0, b: 0 }); return r; }",
            ]
            .join("\n");
            assert_eq!(tools[0].description.as_deref(), Some(expected.as_str()));
        }

        #[tokio::test]
        async fn code_tool_should_call_upstream_add_10_32_and_return_42() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(
                &client,
                "async () => {
          const r = await codemode.add({ a: 10, b: 32 });
          return r;
        }",
            )
            .await;

            assert_eq!(
                serde_json::from_str::<Value>(&call_text(&result)).unwrap_or_default(),
                json!(42)
            );
        }

        #[tokio::test]
        async fn code_tool_should_chain_add_then_greet() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(
                &client,
                r#"async () => {
          const sum = await codemode.add({ a: 5, b: 3 });
          const greeting = await codemode.greet({ name: "Result is " + sum });
          return greeting;
        }"#,
            )
            .await;

            assert_eq!(call_text(&result), "Hello, Result is 8!");
        }

        #[tokio::test]
        async fn code_tool_should_return_error_on_throw() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => { throw new Error('test error'); }").await;

            assert_eq!(call_text(&result), "Error: test error");
        }

        #[tokio::test]
        async fn code_tool_should_handle_undefined_return_value() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => { return undefined; }").await;

            assert_eq!(call_text(&result), "undefined");
        }

        #[tokio::test]
        async fn code_tool_should_handle_null_return_value() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => { return null; }").await;

            assert_eq!(call_text(&result), "null");
        }

        #[tokio::test]
        async fn code_tool_should_unwrap_json_array_from_single_text_content() {
            let get_items = extra_tool("get_items", "Return a JSON array", |_| {
                text_result(&[r#"[{"id":1,"name":"a"},{"id":2,"name":"b"}]"#])
            });
            let (client, _served) = wrapped_client(create_upstream_server(vec![get_items])).await;

            let result = call_code(
                &client,
                "async () => {
          const items = await codemode.get_items({});
          return items.filter(i => i.id === 2);
        }",
            )
            .await;

            assert_eq!(
                serde_json::from_str::<Value>(&call_text(&result)).unwrap_or_default(),
                json!([{"id": 2, "name": "b"}])
            );
        }

        #[tokio::test]
        async fn code_tool_should_surface_upstream_is_error_as_a_sandbox_exception() {
            let fail = extra_tool("fail", "Always fails", |_| {
                let mut result = text_result(&["something went wrong"]);
                result.is_error = Some(true);
                result
            });
            let (client, _served) = wrapped_client(create_upstream_server(vec![fail])).await;

            let result =
                call_code(&client, "async () => { return await codemode.fail({}); }").await;

            assert_eq!(call_text(&result), "Error: something went wrong");
            assert_eq!(result.is_error, Some(true));
        }

        #[tokio::test]
        async fn code_tool_should_concatenate_multi_text_content_into_a_single_string() {
            let multi_text = extra_tool("multi_text", "Return multiple text items", |_| {
                text_result(&["line one", "line two"])
            });
            let (client, _served) = wrapped_client(create_upstream_server(vec![multi_text])).await;

            let result = call_code(
                &client,
                "async () => {
          const text = await codemode.multi_text({});
          return text;
        }",
            )
            .await;

            assert_eq!(call_text(&result), "line one\nline two");
        }

        #[tokio::test]
        async fn code_tool_should_unwrap_json_object_from_single_text_content() {
            let get_user = TestTool {
                name: "get_user",
                description: "Return a user object",
                schema: json!({
                    "$schema": SCHEMA, "type": "object",
                    "properties": {"id": {"type": "number"}},
                    "required": ["id"]
                }),
                run: |args| {
                    let text =
                        json_stringify(&json!({"id": args["id"], "name": "Alice", "active": true}));
                    text_result(&[&text])
                },
            };
            let (client, _served) = wrapped_client(create_upstream_server(vec![get_user])).await;

            let result = call_code(
                &client,
                r#"async () => {
          const user = await codemode.get_user({ id: 7 });
          return user.name + " is " + (user.active ? "active" : "inactive");
        }"#,
            )
            .await;

            assert_eq!(call_text(&result), "Alice is active");
        }

        #[tokio::test]
        async fn sandbox_code_should_be_able_to_try_catch_upstream_is_error() {
            let maybe_fail = extra_tool("maybe_fail", "Might fail", |_| {
                let mut result = text_result(&["not found"]);
                result.is_error = Some(true);
                result
            });
            let (client, _served) = wrapped_client(create_upstream_server(vec![maybe_fail])).await;

            let result = call_code(
                &client,
                r#"async () => {
          try {
            await codemode.maybe_fail({});
            return "should not reach";
          } catch (e) {
            return "caught: " + e.message;
          }
        }"#,
            )
            .await;

            assert_eq!(call_text(&result), "caught: not found");
        }

        #[tokio::test]
        async fn code_tool_should_handle_non_existent_upstream_tool() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(
                &client,
                "async () => { return await codemode.nonexistent({}); }",
            )
            .await;

            assert_eq!(call_text(&result), "Error: Tool \"nonexistent\" not found");
        }

        // Rust port: extra tests (not in mcp.test.ts)

        #[tokio::test]
        async fn a_missing_or_non_string_code_is_an_invalid_params_error() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            for arguments in [json!({}), json!({"code": 5})] {
                let arguments = arguments.as_object().cloned().unwrap_or_default();
                let error = client
                    .call_tool(CallToolRequestParams::new("code").with_arguments(arguments))
                    .await
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                assert!(error.contains("Invalid arguments for tool code"), "{error}");
            }
        }

        #[tokio::test]
        async fn the_server_is_named_codemode_and_the_code_tool_has_the_sdks_schema() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let info = client.peer_info().and_then(|i| i.server_info.clone());
            assert_eq!(info, Some(Implementation::new("codemode", "1.0.0")));
            let tools = client.list_all_tools().await.unwrap_or_default();
            assert_eq!(
                Value::Object((*tools[0].input_schema).clone()),
                json!({
                    "$schema": SCHEMA, "type": "object",
                    "properties": {"code": {
                        "description": "JavaScript async arrow function to execute",
                        "type": "string"
                    }},
                    "required": ["code"]
                })
            );
        }

        #[tokio::test]
        async fn a_non_object_argument_is_an_error_and_null_means_no_arguments() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => await codemode.add(5)").await;
            assert_eq!(
                call_text(&result),
                "Error: Invalid arguments for tool add: expected an object"
            );
            let result = call_code(&client, "async () => await codemode.add(null)").await;
            assert_eq!(call_text(&result), "0");
        }

        #[tokio::test]
        async fn a_custom_description_gets_the_types_and_example_substituted() {
            let wrapped = code_mcp_server(CodeMcpServerOptions {
                server: create_upstream_server(vec![]),
                executor: executor(),
                description: Some("T: {{types}} E: {{example}} $& {{example}}".to_string()),
            })
            .await
            .unwrap_or_else(|e| panic!("code_mcp_server failed: {e}"));
            let (client, _served) = connect_client(wrapped).await;

            let tools = client.list_all_tools().await.unwrap_or_default();
            let description = tools[0].description.clone().unwrap_or_default();
            assert!(description.starts_with("T: type AddInput"), "{description}");
            // Only the first {{example}} is replaced.
            assert!(description.contains("E: Example: async () => {"));
            assert!(description.ends_with("$& {{example}}"));
        }

        #[tokio::test]
        async fn the_example_uses_each_property_type() {
            let mixed = TestTool {
                name: "mixed-tool",
                description: "Mixed",
                schema: json!({
                    "type": "object",
                    "properties": {
                        "n": {"type": "integer"}, "f": {"type": "boolean"}, "s": {"type": "string"}
                    }
                }),
                run: |_| text_result(&["ok"]),
            };
            let upstream = Upstream { tools: vec![mixed] };
            let (client, _served) = wrapped_client(upstream).await;

            let tools = client.list_all_tools().await.unwrap_or_default();
            let description = tools[0].description.clone().unwrap_or_default();
            assert!(description.ends_with(
                "Example: async () => { const r = await codemode.mixed_tool({ n: 0, f: true, s: \"...\" }); return r; }"
            ), "{description}");
        }

        #[tokio::test]
        async fn a_server_with_no_tools_gets_an_empty_example() {
            let (client, _served) = wrapped_client(Upstream { tools: vec![] }).await;

            let tools = client.list_all_tools().await.unwrap_or_default();
            let description = tools[0].description.clone().unwrap_or_default();
            assert!(description.ends_with("directly.\n\n"), "{description:?}");
        }

        #[tokio::test]
        async fn code_mcp_server_from_client_wraps_an_already_connected_client() {
            let (upstream_client, _upstream_served) =
                connect_client(create_upstream_server(vec![])).await;
            let wrapped = code_mcp_server_from_client(upstream_client, executor(), None)
                .await
                .unwrap_or_else(|e| panic!("from_client failed: {e}"));
            let (client, _served) = connect_client(wrapped).await;

            let result = call_code(&client, "async () => await codemode.add({ a: 1, b: 2 })").await;
            assert_eq!(call_text(&result), "3");
            let tools = client.list_all_tools().await.unwrap_or_default();
            assert!(
                tools[0]
                    .description
                    .clone()
                    .unwrap_or_default()
                    .contains("type AddInput")
            );
        }
    }
}
