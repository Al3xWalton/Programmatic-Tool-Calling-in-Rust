//! Port of packages/codemode/src/mcp.ts (codemode 0.5.9, 4d40001), the shared
//! utilities and `codeMcpServer`.
//!
//! `code_mcp_server` wraps an MCP server so that a model sees a single `code`
//! tool, whose JavaScript calls every upstream tool as `codemode.<tool>()`.
//! `open_api_mcp_server` serves `search` and `execute` tools over an OpenAPI
//! spec: the model's JavaScript reads the spec with its `$ref`s resolved inside
//! the sandbox, and calls the API through a host-side callback, so credentials
//! never enter the sandbox.

use std::any::Any;
use std::fmt::Display;
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ContentBlock, ErrorData, Implementation, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RunningService};
use rmcp::{ClientHandler, RoleClient, RoleServer, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::codec::json_view;
use crate::executor_types::{BoxFuture, Executor, ResolvedProvider, ToolFn, tool_fn};
use crate::js::{json_stringify, json_stringify_pretty, replace_first};
use crate::json_schema_types::{
    JsonSchemaToolDescriptor, JsonSchemaToolDescriptors, generate_types_from_json_schema,
};
use crate::normalize::normalize_code;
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
// The result's binary and BigInt values stay in their codec envelopes, so
// `json_view` first gives what `JSON.stringify` sees for them in Code Mode: a
// `Uint8Array` as an index-keyed object, an `ArrayBuffer` as `{}`. A BigInt
// makes `JSON.stringify` throw: `truncateResult` catches that and returns the
// value, and the throw from the next `JSON.stringify` here reaches the code
// tool's handler, which answers `Error: <message>`; so it is an `Err`.
pub fn response_text(content: Option<&Value>) -> Result<String, String> {
    let Some(content) = content else {
        return Ok("undefined".to_string());
    };
    let content = json_view(content, None)?;
    let shaped = truncate_result(
        &content,
        Some(&TruncateOptions {
            max_chars: Some(MAX_RESPONSE_CHARS),
            max_tokens: None,
        }),
    );
    if let Value::String(s) = shaped.as_ref() {
        return Ok(s.clone());
    }
    let pretty = json_stringify_pretty(&shaped);
    if utf16_len(&pretty) <= MAX_RESPONSE_CHARS {
        Ok(pretty)
    } else {
        Ok(json_stringify(&shaped))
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
    code_input_schema_described("JavaScript async arrow function to execute")
}

/// The same schema for a `{ code: z.string().describe(description) }` input.
fn code_input_schema_described(description: &str) -> Map<String, Value> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {
            "code": {
                "description": description,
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
            None => match response_text(result.result.as_ref()) {
                Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
                Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
                    "Error: {}",
                    format_error(&error)
                ))]),
            },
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

// -- openApiMcpServer --

/// The HTTP method of a `RequestOptions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestMethod {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    Post,
    #[serde(rename = "PUT")]
    Put,
    #[serde(rename = "PATCH")]
    Patch,
    #[serde(rename = "DELETE")]
    Delete,
}

/// What the sandbox passes to `codemode.request()`:
///
/// ```text
/// interface RequestOptions {
///   method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
///   path: string;
///   query?: Record<string, string | number | boolean | undefined>;
///   body?: unknown;
///   contentType?: string;
///   rawBody?: boolean;
/// }
/// ```
// Rust port: `query` is a JSON object whose values are strings, numbers or
// booleans (a JavaScript `undefined` value is dropped by the JSON the sandbox
// sends, so it never arrives). A `body` of `null` reads back as `None`: serde
// can't tell it from an absent one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestOptions {
    pub method: RequestMethod,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_body: Option<bool>,
}

/// MCP context for the outer `execute` tool call.
///
/// This remains in trusted host code and is never exposed to the sandbox.
/// Use it only while the outer tool call is active.
// Rust port: the SDK's `RequestHandlerExtra<ServerRequest,
// ServerNotification>` is rmcp's `RequestContext<RoleServer>`: `id` is the
// request id, `ct` the cancellation token (the `signal`), `meta` the request's
// `_meta`, `extensions` what the transport attached, and `peer` the way back to
// the client (`peer.send_request(...)` for elicitation, sampling and roots;
// `peer.notify_*` for notifications).
pub type OpenApiMcpRequestContext = RequestContext<RoleServer>;

/// Handle an API request from sandbox code on the trusted host.
///
/// The context belongs to the outer MCP `execute` tool call. It can be used
/// to associate elicitation, sampling, roots, and notifications with that
/// call's response stream.
///
/// This callback runs while the sandbox is still suspended on its
/// `codemode.request()` call, so the executor timeout covers the whole wait.
/// The default executor timeout (60s) matches the elicitation timeout, so the
/// default config already lets an elicitation finish. If you lower the
/// executor timeout below the elicitation timeout, the sandbox aborts the
/// call before the user can respond.
// Rust port: the first argument is the sandbox's argument as it arrived. The
// TypeScript casts it to `RequestOptions` without checking it, and so does
// this: it is a JSON `Value` (`Value::Null` when the sandbox passed
// nothing), and `serde_json::from_value::<RequestOptions>` turns it into a
// `RequestOptions` when the callback wants one. An `Err` is the error the
// TypeScript callback would throw; its text reaches the model as
// `Error: <text>`.
pub type OpenApiRequestFn = Arc<
    dyn Fn(Value, OpenApiMcpRequestContext) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

/// Options for `open_api_mcp_server`.
pub struct OpenApiMcpServerOptions {
    pub spec: Map<String, Value>,
    pub executor: Arc<dyn Executor>,
    pub request: OpenApiRequestFn,
    /// Defaults to "openapi".
    pub name: Option<String>,
    /// Defaults to "1.0.0".
    pub version: Option<String>,
    /// Appended to the `execute` tool's description.
    pub description: Option<String>,
}

const SPEC_TYPES: &str = r##"
// OpenAPI 3.x spec with $refs resolved inline.
// The spec object follows the standard OpenAPI 3.x structure.

interface OperationObject {
  summary?: string;
  description?: string;
  operationId?: string;
  tags?: string[];
  parameters?: Array<{
    name: string;
    in: "query" | "header" | "path" | "cookie";
    required?: boolean;
    schema?: unknown;
    description?: string;
  }>;
  requestBody?: {
    required?: boolean;
    description?: string;
    content?: Record<string, { schema?: unknown }>;
  };
  responses?: Record<string, {
    description?: string;
    content?: Record<string, { schema?: unknown }>;
  }>;
  security?: Array<Record<string, string[]>>;
  deprecated?: boolean;
}

interface PathItem {
  summary?: string;
  description?: string;
  get?: OperationObject;
  post?: OperationObject;
  put?: OperationObject;
  patch?: OperationObject;
  delete?: OperationObject;
  head?: OperationObject;
  options?: OperationObject;
  trace?: OperationObject;
  parameters?: OperationObject["parameters"];
}

interface OpenApiSpec {
  openapi: string;
  info: { title: string; version: string; description?: string };
  paths: Record<string, PathItem>;
  servers?: Array<{ url: string; description?: string }>;
  components?: Record<string, unknown>;
  tags?: Array<{ name: string; description?: string }>;
}
"##;

static SEARCH_TYPES: LazyLock<String> = LazyLock::new(|| {
    format!("{SPEC_TYPES}\ndeclare const codemode: {{\n  spec(): Promise<OpenApiSpec>;\n}};\n")
});

static REQUEST_TYPES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}{SPEC_TYPES}{}",
        r##"
interface RequestOptions {
  method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  path: string;
  query?: Record<string, string | number | boolean | undefined>;
  body?: unknown;
  contentType?: string;
  rawBody?: boolean;
}

"##,
        r##"

declare const codemode: {
  spec(): Promise<OpenApiSpec>;
  request(options: RequestOptions): Promise<unknown>;
};
"##
    )
});

/// The sandbox code for a `search` or `execute` call: it defines `codemode`
/// (`spec()`, and `request()` when `include_request`) and runs the model's
/// code against it.
fn create_open_api_sandbox_code(
    code: &str,
    spec: &Map<String, Value>,
    include_request: bool,
) -> String {
    let normalized = normalize_code(code);
    let spec_json = json_stringify(&Value::Object(spec.clone())).replace('<', "\\u003c");
    let request_fn = if include_request {
        "request: async (options) => await __openapiHost.request(options)"
    } else {
        ""
    };

    let mut sandbox = String::new();
    sandbox.push_str(
        r##"async () => {
const __rawSpec = "##,
    );
    sandbox.push_str(&spec_json);
    sandbox.push_str(
        r##";
const __refCache = new Map();
const __cloneResolvedRef = (value) => structuredClone(value);
const __resolveRefs = (obj, root, seen = new Set()) => {
  if (obj === null || obj === undefined) return obj;
  if (typeof obj !== "object") return obj;
  if (Array.isArray(obj)) return obj.map((item) => __resolveRefs(item, root, seen));

  if (Object.prototype.hasOwnProperty.call(obj, "$ref") && typeof obj.$ref === "string") {
    const ref = obj.$ref;
    if (seen.has(ref)) return { $circular: ref };
    if (!ref.startsWith("#/")) return obj;
    if (__refCache.has(ref)) return __cloneResolvedRef(__refCache.get(ref));
    seen.add(ref);

    const parts = ref
      .slice(2)
      .split("/")
      .map((s) => s.replace(/~1/g, "/").replace(/~0/g, "~"));
    let resolved = root;
    for (const part of parts) resolved = resolved?.[part];
    const result = __resolveRefs(resolved, root, seen);
    seen.delete(ref);
    __refCache.set(ref, result);
    return __cloneResolvedRef(result);
  }

  const result = {};
  for (const [key, value] of Object.entries(obj)) result[key] = __resolveRefs(value, root, seen);
  return result;
};
let __resolvedSpec;
const codemode = {
  spec: async () => (__resolvedSpec ??= __resolveRefs(__rawSpec, __rawSpec))"##,
    );
    if !request_fn.is_empty() {
        sandbox.push_str(",\n  ");
        sandbox.push_str(request_fn);
    }
    sandbox.push_str(
        r##"
};
return await ("##,
    );
    sandbox.push_str(&normalized);
    sandbox.push_str(
        r##")();
}"##,
    );
    sandbox
}

fn search_description() -> String {
    format!(
        "{}{}{}",
        r##"Search the OpenAPI spec. codemode.spec() returns $refs resolved inline.

Types:
"##,
        *SEARCH_TYPES,
        r##"

Your code must be an async arrow function that returns the result.

Examples:

// List all paths
async () => {
  const spec = await codemode.spec();
  return Object.keys(spec.paths);
}

// Find endpoints by tag
async () => {
  const spec = await codemode.spec();
  const results = [];
  for (const [path, methods] of Object.entries(spec.paths)) {
    for (const [method, op] of Object.entries(methods)) {
      if (op.tags?.some(t => t.toLowerCase() === 'your_tag')) {
        results.push({ method: method.toUpperCase(), path, summary: op.summary });
      }
    }
  }
  return results;
}"##
    )
}

fn execute_description(description: Option<&str>) -> String {
    let mut text = format!(
        "{}{}{}",
        r##"Execute API calls using JavaScript code. First use 'search' to find the right endpoints.

Available in your code:
"##,
        *REQUEST_TYPES,
        r##"

Your code must be an async arrow function that returns the result.

Example:
async () => {
  return await codemode.request({ method: "GET", path: "/your/endpoint" });
}"##
    );
    if let Some(description) = description.filter(|d| !d.is_empty()) {
        text.push_str("\n\n");
        text.push_str(description);
    }
    text
}

/// The server `open_api_mcp_server` returns: it serves two tools, `search`
/// and `execute`.
pub struct OpenApiMcpServer {
    name: String,
    version: String,
    spec: Map<String, Value>,
    executor: Arc<dyn Executor>,
    request: OpenApiRequestFn,
    search_tool: Tool,
    execute_tool: Tool,
}

/// Create an MCP server with search + execute tools from an OpenAPI spec.
///
/// The search tool lets the LLM query the spec to find endpoints.
/// The execute tool lets the LLM call the API via a user-provided
/// request function that runs on the host (auth never enters the sandbox).
// Rust port: the SDK's `CfWorkerJsonSchemaValidator` has no counterpart, as
// in `code_mcp_server`: rmcp does not validate structured output.
pub fn open_api_mcp_server(options: OpenApiMcpServerOptions) -> OpenApiMcpServer {
    let OpenApiMcpServerOptions {
        spec,
        executor,
        request,
        name,
        version,
        description,
    } = options;
    let name = name.unwrap_or_else(|| "openapi".to_string());
    let version = version.unwrap_or_else(|| "1.0.0".to_string());

    // --- search tool ---
    let search_tool = Tool::new(
        "search",
        search_description(),
        code_input_schema_described("JavaScript async arrow function to search the spec"),
    );

    // --- execute tool ---
    let execute_tool = Tool::new(
        "execute",
        execute_description(description.as_deref()),
        code_input_schema_described("JavaScript async arrow function to execute"),
    );

    OpenApiMcpServer {
        name,
        version,
        spec,
        executor,
        request,
        search_tool,
        execute_tool,
    }
}

impl OpenApiMcpServer {
    /// The `search` tool's handler (`include_request` false), or the
    /// `execute` tool's (true, with the outer call's `context`).
    async fn run_sandbox(
        &self,
        code: &str,
        context: Option<OpenApiMcpRequestContext>,
    ) -> CallToolResult {
        let sandbox_code = create_open_api_sandbox_code(code, &self.spec, context.is_some());
        let providers = match context {
            None => Vec::new(),
            Some(context) => {
                let request = Arc::clone(&self.request);
                let mut fns: IndexMap<String, ToolFn> = IndexMap::new();
                fns.insert(
                    "request".to_string(),
                    tool_fn(move |args: Vec<Value>| {
                        let request = Arc::clone(&request);
                        let context = context.clone();
                        // `(args) => requestFn(args as RequestOptions, context)`
                        // takes the first argument only.
                        let first = args.into_iter().next().unwrap_or(Value::Null);
                        async move { request(first, context).await }
                    }),
                );
                vec![ResolvedProvider {
                    name: "__openapiHost".to_string(),
                    fns,
                    prelude: None,
                }]
            }
        };
        // Rust port: `Executor::execute` never fails, so the TypeScript
        // `catch` (which gives `Error: <message>`) has nothing to catch.
        let result = self.executor.execute(&sandbox_code, providers, None).await;
        match result.error.filter(|e| !e.is_empty()) {
            Some(error) => {
                CallToolResult::error(vec![ContentBlock::text(format!("Error: {error}"))])
            }
            None => match response_text(result.result.as_ref()) {
                Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
                Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
                    "Error: {}",
                    format_error(&error)
                ))]),
            },
        }
    }
}

impl ServerHandler for OpenApiMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(self.name.clone(), self.version.clone()))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![
            self.search_tool.clone(),
            self.execute_tool.clone(),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        if name != "search" && name != "execute" {
            return Err(ErrorData::invalid_params(
                format!("Tool {name} not found"),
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
                    format!("Invalid arguments for tool {name}: code: expected string"),
                    None,
                )
            })?;
        let context = (name == "execute").then_some(context);
        Ok(self.run_sandbox(code, context).await.into())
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
            assert_eq!(response_text(None).unwrap(), "undefined");
        }

        #[test]
        fn a_short_string_comes_back_as_is() {
            assert_eq!(
                response_text(Some(&json!("hi \"there\""))).unwrap(),
                "hi \"there\""
            );
        }

        #[test]
        fn an_envelope_shaped_object_with_invalid_base64_is_printed_as_it_is() {
            let value = json!({"__codemode_binary_v1__": "Uint8Array", "data": "a"});
            assert_eq!(
                response_text(Some(&value)).unwrap(),
                json_stringify_pretty(&value)
            );
        }

        #[test]
        fn a_value_is_pretty_printed_when_it_fits() {
            assert_eq!(
                response_text(Some(&json!({"a": [1, 2]}))).unwrap(),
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
            assert_eq!(response_text(Some(&value)).unwrap(), compact);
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

        #[tokio::test(flavor = "multi_thread")]
        async fn a_bigint_result_is_an_error_with_v8s_message() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => 10n").await;

            assert_eq!(
                call_text(&result),
                "Error: Do not know how to serialize a BigInt"
            );
            assert_eq!(result.is_error, Some(true));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_nested_bigint_result_is_the_same_error() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => ({ a: [1, { n: 10n }] })").await;

            assert_eq!(
                call_text(&result),
                "Error: Do not know how to serialize a BigInt"
            );
            assert_eq!(result.is_error, Some(true));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_uint8array_result_is_its_index_keyed_bytes() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => new Uint8Array([1, 2])").await;

            assert_eq!(call_text(&result), "{\n  \"0\": 1,\n  \"1\": 2\n}");
            assert_ne!(result.is_error, Some(true));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_arraybuffer_result_is_an_empty_object() {
            let (client, _served) = wrapped_client(create_upstream_server(vec![])).await;

            let result = call_code(&client, "async () => new Uint8Array([1, 2]).buffer").await;

            assert_eq!(call_text(&result), "{}");
        }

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
            // The example lists properties in the schema's order, which is
            // insertion order only with the `preserve-order` feature.
            let example = if cfg!(feature = "preserve-order") {
                "Example: async () => { const r = await codemode.mixed_tool({ n: 0, f: true, s: \"...\" }); return r; }"
            } else {
                "Example: async () => { const r = await codemode.mixed_tool({ f: true, n: 0, s: \"...\" }); return r; }"
            };
            assert!(description.ends_with(example), "{description}");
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

    mod open_api_mcp_server {
        use super::*;
        use rmcp::model::{
            ClientResult, ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
            ElicitationSchema, RequestId, ServerRequest,
        };
        use std::future::Future;
        use std::sync::Mutex;

        fn sample_spec() -> Map<String, Value> {
            to_map(json!({
                "openapi": "3.0.0",
                "paths": {
                    "/users": {
                        "get": {
                            "summary": "List users",
                            "tags": ["users"],
                            "parameters": [{"name": "limit", "in": "query", "schema": {"type": "integer"}}]
                        },
                        "post": {
                            "summary": "Create user",
                            "tags": ["users"],
                            "requestBody": {"content": {"application/json": {"schema": {
                                "type": "object", "properties": {"name": {"type": "string"}}
                            }}}}
                        }
                    },
                    "/users/{id}": {
                        "get": {
                            "summary": "Get user by ID",
                            "tags": ["users"],
                            "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}]
                        }
                    }
                }
            }))
        }

        fn to_map(value: Value) -> Map<String, Value> {
            match value {
                Value::Object(map) => map,
                _ => Map::new(),
            }
        }

        /// `buildReferencedOpenApiSpec`
        fn build_referenced_open_api_spec(
            operations: usize,
            properties: usize,
        ) -> Map<String, Value> {
            let big_schema = json!({
                "type": "object",
                "properties": (0..properties)
                    .map(|i| (format!("field_{i}"), json!({"type": "string", "description": "x".repeat(100)})))
                    .collect::<Map<String, Value>>()
            });
            to_map(json!({
                "openapi": "3.1.0",
                "info": {"title": "Synthetic", "version": "1"},
                "paths": (0..operations)
                    .map(|i| (format!("/items/{i}"), json!({"get": {
                        "operationId": format!("getItem{i}"),
                        "responses": {"200": {
                            "description": "ok",
                            "content": {"application/json": {
                                "schema": {"$ref": "#/components/schemas/BigSchema"}
                            }}
                        }}
                    }})))
                    .collect::<Map<String, Value>>(),
                "components": {"schemas": {"BigSchema": big_schema}}
            }))
        }

        /// `request: async () => ({})`
        fn empty_request() -> OpenApiRequestFn {
            request_fn(|_, _| async { Ok(json!({})) })
        }

        fn request_fn<F, Fut>(f: F) -> OpenApiRequestFn
        where
            F: Fn(Value, OpenApiMcpRequestContext) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<Value, String>> + Send + 'static,
        {
            Arc::new(move |options, context| Box::pin(f(options, context)))
        }

        fn server_for(spec: Map<String, Value>, request: OpenApiRequestFn) -> OpenApiMcpServer {
            open_api_mcp_server(OpenApiMcpServerOptions {
                spec,
                executor: executor(),
                request,
                name: None,
                version: None,
                description: None,
            })
        }

        /// A custom executor, as the tests' `{ execute: async () => ({ result }) }`.
        struct FixedExecutor(Value);

        impl Executor for FixedExecutor {
            fn execute<'a>(
                &'a self,
                _code: &'a str,
                _providers: Vec<ResolvedProvider>,
                _options: Option<crate::executor_types::ExecuteOptions>,
            ) -> BoxFuture<'a, crate::executor_types::ExecuteResult> {
                Box::pin(async move {
                    crate::executor_types::ExecuteResult {
                        result: Some(self.0.clone()),
                        ..Default::default()
                    }
                })
            }
        }

        fn server_with_executor(executor: Arc<dyn Executor>) -> OpenApiMcpServer {
            open_api_mcp_server(OpenApiMcpServerOptions {
                spec: sample_spec(),
                executor,
                request: empty_request(),
                name: None,
                version: None,
                description: None,
            })
        }

        async fn call_tool_named<C: ClientHandler>(
            client: &RunningService<RoleClient, C>,
            name: &'static str,
            code: &str,
        ) -> CallToolResult {
            let arguments = json!({"code": code})
                .as_object()
                .cloned()
                .unwrap_or_default();
            client
                .call_tool(CallToolRequestParams::new(name).with_arguments(arguments))
                .await
                .unwrap_or_else(|e| panic!("call failed: {e}"))
        }

        async fn tool_description(client: &TestClient, name: &str) -> Option<String> {
            let tools = client.list_all_tools().await.unwrap_or_default();
            tools
                .iter()
                .find(|t| t.name == name)
                .and_then(|t| t.description.as_ref().map(|d| d.to_string()))
        }

        fn parsed(result: &CallToolResult) -> Value {
            serde_json::from_str(&call_text(result)).unwrap_or_default()
        }

        #[tokio::test]
        async fn should_expose_search_and_execute_tools() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            let tools = client.list_all_tools().await.unwrap_or_default();
            let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
            names.sort();
            assert_eq!(names, vec!["execute", "search"]);
        }

        // Rust port: not ported: "should use the Workers-safe JSON schema
        // validator by default": it checks that the server holds a
        // `CfWorkerJsonSchemaValidator`; rmcp has no schema validator (see
        // `open_api_mcp_server`).

        #[tokio::test]
        async fn search_tool_description_should_match_snapshot() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            // The "openApiMcpServer > search tool description should match
            // snapshot 1" entry in tests/__snapshots__/mcp.test.ts.snap.
            let expected = r##"Search the OpenAPI spec. codemode.spec() returns $refs resolved inline.

Types:

// OpenAPI 3.x spec with $refs resolved inline.
// The spec object follows the standard OpenAPI 3.x structure.

interface OperationObject {
  summary?: string;
  description?: string;
  operationId?: string;
  tags?: string[];
  parameters?: Array<{
    name: string;
    in: "query" | "header" | "path" | "cookie";
    required?: boolean;
    schema?: unknown;
    description?: string;
  }>;
  requestBody?: {
    required?: boolean;
    description?: string;
    content?: Record<string, { schema?: unknown }>;
  };
  responses?: Record<string, {
    description?: string;
    content?: Record<string, { schema?: unknown }>;
  }>;
  security?: Array<Record<string, string[]>>;
  deprecated?: boolean;
}

interface PathItem {
  summary?: string;
  description?: string;
  get?: OperationObject;
  post?: OperationObject;
  put?: OperationObject;
  patch?: OperationObject;
  delete?: OperationObject;
  head?: OperationObject;
  options?: OperationObject;
  trace?: OperationObject;
  parameters?: OperationObject["parameters"];
}

interface OpenApiSpec {
  openapi: string;
  info: { title: string; version: string; description?: string };
  paths: Record<string, PathItem>;
  servers?: Array<{ url: string; description?: string }>;
  components?: Record<string, unknown>;
  tags?: Array<{ name: string; description?: string }>;
}

declare const codemode: {
  spec(): Promise<OpenApiSpec>;
};


Your code must be an async arrow function that returns the result.

Examples:

// List all paths
async () => {
  const spec = await codemode.spec();
  return Object.keys(spec.paths);
}

// Find endpoints by tag
async () => {
  const spec = await codemode.spec();
  const results = [];
  for (const [path, methods] of Object.entries(spec.paths)) {
    for (const [method, op] of Object.entries(methods)) {
      if (op.tags?.some(t => t.toLowerCase() === 'your_tag')) {
        results.push({ method: method.toUpperCase(), path, summary: op.summary });
      }
    }
  }
  return results;
}"##;
            assert_eq!(
                tool_description(&client, "search").await.as_deref(),
                Some(expected)
            );
        }

        #[tokio::test]
        async fn execute_tool_description_should_match_snapshot() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            // The "openApiMcpServer > execute tool description should match
            // snapshot 1" entry in tests/__snapshots__/mcp.test.ts.snap.
            let expected = r##"Execute API calls using JavaScript code. First use 'search' to find the right endpoints.

Available in your code:

interface RequestOptions {
  method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  path: string;
  query?: Record<string, string | number | boolean | undefined>;
  body?: unknown;
  contentType?: string;
  rawBody?: boolean;
}


// OpenAPI 3.x spec with $refs resolved inline.
// The spec object follows the standard OpenAPI 3.x structure.

interface OperationObject {
  summary?: string;
  description?: string;
  operationId?: string;
  tags?: string[];
  parameters?: Array<{
    name: string;
    in: "query" | "header" | "path" | "cookie";
    required?: boolean;
    schema?: unknown;
    description?: string;
  }>;
  requestBody?: {
    required?: boolean;
    description?: string;
    content?: Record<string, { schema?: unknown }>;
  };
  responses?: Record<string, {
    description?: string;
    content?: Record<string, { schema?: unknown }>;
  }>;
  security?: Array<Record<string, string[]>>;
  deprecated?: boolean;
}

interface PathItem {
  summary?: string;
  description?: string;
  get?: OperationObject;
  post?: OperationObject;
  put?: OperationObject;
  patch?: OperationObject;
  delete?: OperationObject;
  head?: OperationObject;
  options?: OperationObject;
  trace?: OperationObject;
  parameters?: OperationObject["parameters"];
}

interface OpenApiSpec {
  openapi: string;
  info: { title: string; version: string; description?: string };
  paths: Record<string, PathItem>;
  servers?: Array<{ url: string; description?: string }>;
  components?: Record<string, unknown>;
  tags?: Array<{ name: string; description?: string }>;
}


declare const codemode: {
  spec(): Promise<OpenApiSpec>;
  request(options: RequestOptions): Promise<unknown>;
};


Your code must be an async arrow function that returns the result.

Example:
async () => {
  return await codemode.request({ method: "GET", path: "/your/endpoint" });
}"##;
            assert_eq!(
                tool_description(&client, "execute").await.as_deref(),
                Some(expected)
            );
        }

        #[tokio::test]
        async fn search_tool_should_list_spec_paths_via_codemode_spec() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            let result = call_tool_named(
                &client,
                "search",
                "async () => { const spec = await codemode.spec(); return Object.keys(spec.paths); }",
            )
            .await;

            assert_eq!(parsed(&result), json!(["/users", "/users/{id}"]));
        }

        #[tokio::test]
        async fn search_tool_should_return_first_operation_summary() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            let result = call_tool_named(
                &client,
                "search",
                "async () => { const spec = await codemode.spec(); return spec.paths['/users'].get.summary; }",
            )
            .await;

            assert_eq!(call_text(&result), "List users");
        }

        /// Serves `inner` and records the id of each `tools/call` the
        /// transport delivered, as the test's patched `clientTransport.send`
        /// records the id of the `tools/call` message sent.
        // Rust port: rmcp gives no hook on the client transport's `send`, so
        // the id is read where the call arrives in the server instead.
        struct RecordingServer {
            inner: OpenApiMcpServer,
            call_ids: Arc<Mutex<Vec<RequestId>>>,
        }

        impl ServerHandler for RecordingServer {
            fn get_info(&self) -> ServerConfig {
                self.inner.get_info()
            }

            async fn list_tools(
                &self,
                request: Option<PaginatedRequestParams>,
                context: RequestContext<RoleServer>,
            ) -> Result<ListToolsResult, ErrorData> {
                self.inner.list_tools(request, context).await
            }

            async fn call_tool(
                &self,
                request: CallToolRequestParams,
                context: RequestContext<RoleServer>,
            ) -> Result<CallToolResponse, ErrorData> {
                self.call_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(context.id.clone());
                self.inner.call_tool(request, context).await
            }
        }

        #[tokio::test]
        async fn execute_request_callback_receives_the_originating_mcp_request_context() {
            let callback_request_id: Arc<Mutex<Option<RequestId>>> = Arc::new(Mutex::new(None));
            let seen = Arc::clone(&callback_request_id);
            let request = request_fn(move |options, context| {
                let seen = Arc::clone(&seen);
                async move {
                    let options: RequestOptions =
                        serde_json::from_value(options).map_err(|e| e.to_string())?;
                    *seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(context.id.clone());
                    Ok(json!({
                        "method": options.method,
                        "path": options.path,
                        "requestId": context.id,
                        // `context.signal instanceof AbortSignal`
                        "hasSignal": !context.ct.is_cancelled()
                    }))
                }
            });
            let call_ids = Arc::new(Mutex::new(Vec::new()));
            let (client, _served) = connect_client(RecordingServer {
                inner: server_for(sample_spec(), request),
                call_ids: Arc::clone(&call_ids),
            })
            .await;

            let result = call_tool_named(
                &client,
                "execute",
                r#"async () => await codemode.request({ method: "GET", path: "/users" })"#,
            )
            .await;

            let ids = call_ids.lock().unwrap_or_else(|e| e.into_inner()).clone();
            assert_eq!(ids.len(), 1);
            let tool_call_request_id = ids[0].clone();
            assert_eq!(
                *callback_request_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                Some(tool_call_request_id.clone())
            );
            assert_eq!(
                parsed(&result),
                json!({
                    "method": "GET",
                    "path": "/users",
                    "requestId": tool_call_request_id,
                    "hasSignal": true
                })
            );
        }

        #[tokio::test]
        async fn keeps_request_contexts_isolated_across_concurrent_executions() {
            let callback_request_ids: Arc<Mutex<Map<String, Value>>> =
                Arc::new(Mutex::new(Map::new()));
            let both_callbacks_arrived = Arc::new(tokio::sync::Barrier::new(2));
            let ids = Arc::clone(&callback_request_ids);
            let barrier = Arc::clone(&both_callbacks_arrived);
            let request = request_fn(move |options, context| {
                let ids = Arc::clone(&ids);
                let barrier = Arc::clone(&barrier);
                async move {
                    let options: RequestOptions =
                        serde_json::from_value(options).map_err(|e| e.to_string())?;
                    let request_id = json!(context.id);
                    ids.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(options.path.clone(), request_id.clone());
                    // `arrivals === 2` releases both: neither callback goes on
                    // until both have arrived.
                    barrier.wait().await;
                    Ok(json!({"path": options.path, "requestId": request_id}))
                }
            });
            let (client, _served) = connect_client(server_for(sample_spec(), request)).await;

            let call = |path: &'static str| {
                let client = &client;
                async move {
                    call_tool_named(
                        client,
                        "execute",
                        &format!(
                            r#"async () => await codemode.request({{ method: "GET", path: "{path}" }})"#
                        ),
                    )
                    .await
                }
            };
            let (a, b) = tokio::join!(call("/a"), call("/b"));

            let ids = callback_request_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let a_request_id = ids.get("/a").cloned();
            let b_request_id = ids.get("/b").cloned();
            assert!(a_request_id.is_some());
            assert!(b_request_id.is_some());
            assert_ne!(a_request_id, b_request_id);
            assert_eq!(
                vec![parsed(&a), parsed(&b)],
                vec![
                    json!({"path": "/a", "requestId": a_request_id}),
                    json!({"path": "/b", "requestId": b_request_id})
                ]
            );
        }

        /// The test's `Client` with `capabilities: { elicitation: { form: {} } }`
        /// and its `ElicitRequestSchema` handler.
        struct ElicitingClient {
            messages: Arc<Mutex<Vec<String>>>,
        }

        impl ClientHandler for ElicitingClient {
            fn get_info(&self) -> ClientConfig {
                ClientConfig::new(
                    ClientCapabilities::builder().enable_elicitation().build(),
                    Implementation::new("test-client", "1.0.0"),
                )
            }

            async fn create_elicitation(
                &self,
                request: ElicitRequestParams,
                _context: RequestContext<RoleClient>,
            ) -> Result<ElicitResult, ErrorData> {
                // Rust port: the TypeScript handler asserts the message in
                // place; a panic here would be lost in rmcp's task, so the
                // message is recorded and the test checks it afterwards.
                if let ElicitRequestParams::FormElicitationParams { message, .. } = request {
                    self.messages
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(message);
                }
                Ok(ElicitResult::new(ElicitationAction::Accept)
                    .with_content(json!({"approved": true})))
            }
        }

        #[tokio::test]
        async fn lets_request_callbacks_elicit_input_for_the_originating_tool_call() {
            // Rust port: `server.server.elicitInput(...)` is the peer's
            // `create_elicitation`, which rmcp builds only with its
            // `elicitation` feature (an extra dependency). The same request is
            // sent here with `peer.send_request`, which is always there.
            let request = request_fn(|options, context| async move {
                let options: RequestOptions =
                    serde_json::from_value(options).map_err(|e| e.to_string())?;
                let method = serde_json::to_value(options.method).map_err(|e| e.to_string())?;
                let requested_schema = ElicitationSchema::builder()
                    .required_bool("approved")
                    .build()
                    .map_err(|e| format!("{e:?}"))?;
                let params = ElicitRequestParams::FormElicitationParams {
                    meta: None,
                    message: format!(
                        "Allow {} {}?",
                        method.as_str().unwrap_or_default(),
                        options.path
                    ),
                    requested_schema,
                };
                let response = context
                    .peer
                    .send_request(ServerRequest::ElicitRequest(ElicitRequest::new(params)))
                    .await
                    .map_err(|e| e.to_string())?;
                match response {
                    ClientResult::ElicitResult(elicitation) => {
                        serde_json::to_value(elicitation).map_err(|e| e.to_string())
                    }
                    other => Err(format!("unexpected response: {other:?}")),
                }
            });
            let server = server_for(sample_spec(), request);
            let messages = Arc::new(Mutex::new(Vec::new()));
            let (client_transport, server_transport) = tokio::io::duplex(1 << 20);
            let (_served, client) = tokio::try_join!(
                async {
                    server
                        .serve(server_transport)
                        .await
                        .map_err(|e| e.to_string())
                },
                async {
                    ElicitingClient {
                        messages: Arc::clone(&messages),
                    }
                    .serve(client_transport)
                    .await
                    .map_err(|e| e.to_string())
                },
            )
            .unwrap_or_else(|e| panic!("connect failed: {e}"));

            let result = call_tool_named(
                &client,
                "execute",
                r#"async () => await codemode.request({
          method: "DELETE",
          path: "/users/123"
        })"#,
            )
            .await;

            assert_eq!(
                *messages.lock().unwrap_or_else(|e| e.into_inner()),
                vec!["Allow DELETE /users/123?".to_string()]
            );
            assert_eq!(
                parsed(&result),
                json!({"action": "accept", "content": {"approved": true}})
            );
        }

        #[tokio::test]
        async fn execute_tool_should_proxy_codemode_request_to_host_side_function() {
            let request = request_fn(|options, _| async move {
                let options: RequestOptions =
                    serde_json::from_value(options).map_err(|e| e.to_string())?;
                Ok(json!({
                    "status": 200,
                    "method": options.method,
                    "path": options.path,
                    "data": [{"id": 1, "name": "Alice"}]
                }))
            });
            let (client, _served) = connect_client(server_for(sample_spec(), request)).await;

            let result = call_tool_named(
                &client,
                "execute",
                r#"async () => await codemode.request({ method: "GET", path: "/users" })"#,
            )
            .await;

            assert_eq!(
                parsed(&result),
                json!({
                    "status": 200,
                    "method": "GET",
                    "path": "/users",
                    "data": [{"id": 1, "name": "Alice"}]
                })
            );
        }

        #[tokio::test]
        async fn execute_tool_should_return_error_when_request_throws() {
            let request = request_fn(|_, _| async { Err("unauthorized".to_string()) });
            let (client, _served) = connect_client(server_for(sample_spec(), request)).await;

            let result = call_tool_named(
                &client,
                "execute",
                r#"async () => await codemode.request({ method: "GET", path: "/secret" })"#,
            )
            .await;

            assert_eq!(call_text(&result), "Error: unauthorized");
        }

        #[tokio::test]
        async fn should_resolve_refs_inside_the_sandbox() {
            let spec_with_refs = to_map(json!({
                "openapi": "3.0.0",
                "paths": {"/items": {"get": {
                    "summary": "List items",
                    "responses": {"200": {"content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/ItemList"}
                    }}}}
                }}},
                "components": {"schemas": {"ItemList": {
                    "type": "array",
                    "items": {"type": "object", "properties": {"id": {"type": "string"}}}
                }}}
            }));
            let (client, _served) =
                connect_client(server_for(spec_with_refs, empty_request())).await;

            let result = call_tool_named(
                &client,
                "search",
                "async () => { const spec = await codemode.spec(); return spec.paths['/items'].get.responses['200'].content['application/json'].schema; }",
            )
            .await;

            assert_eq!(
                parsed(&result),
                json!({
                    "type": "array",
                    "items": {"type": "object", "properties": {"id": {"type": "string"}}}
                })
            );
        }

        #[tokio::test]
        async fn search_should_preserve_sandbox_truncation_metadata() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            let result = call_tool_named(&client, "search", "async () => 'x'.repeat(25000)").await;

            let text = call_text(&result);
            assert!(text.contains("--- TRUNCATED ---"), "{text:?}");
            assert!(text.contains("Response was ~6,250 tokens"), "{text:?}");
        }

        #[tokio::test]
        async fn search_keeps_oversized_structured_results_as_valid_json() {
            let executor = Arc::new(FixedExecutor(json!({
                "schema": "fixture_v1",
                "rows": [{"detail": "x".repeat(70_000)}]
            })));
            let (client, _served) = connect_client(server_with_executor(executor)).await;

            let result = call_tool_named(&client, "search", "async () => 'ignored'").await;

            let text = call_text(&result);
            let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
            assert_eq!(parsed["schema"], "fixture_v1");
            assert!(
                parsed["rows"][0]["detail"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("--- TRUNCATED --- 70,000 chars")
            );
            assert!(utf16_len(&text) < 70_000);
        }

        #[tokio::test]
        async fn search_keeps_the_emitted_text_within_budget_when_pretty_printing_would_not() {
            // Compact JSON fits the budget; the same value pretty-printed does not.
            let executor = Arc::new(FixedExecutor(Value::Array(
                (0..4_000).map(|i| json!([i, i])).collect(),
            )));
            let (client, _served) = connect_client(server_with_executor(executor)).await;

            let result = call_tool_named(&client, "search", "async () => 'ignored'").await;

            let text = call_text(&result);
            assert!(utf16_len(&text) <= 24_000);
            assert!(parsed(&result).is_array());
        }

        #[tokio::test]
        async fn search_should_truncate_oversized_string_results_from_custom_executors_on_the_host()
        {
            let executor = Arc::new(FixedExecutor(json!("x".repeat(25000))));
            let (client, _served) = connect_client(server_with_executor(executor)).await;

            let result = call_tool_named(&client, "search", "async () => 'ignored'").await;

            let text = call_text(&result);
            assert!(text.contains("--- TRUNCATED ---"), "{text:?}");
            assert!(text.contains("Response was ~6,250 tokens"), "{text:?}");
        }

        #[tokio::test]
        async fn search_truncates_on_the_host_even_when_the_payload_leads_with_a_marker() {
            let executor = Arc::new(FixedExecutor(json!(format!(
                "--- TRUNCATED ---\n{}",
                "x".repeat(25000)
            ))));
            let (client, _served) = connect_client(server_with_executor(executor)).await;

            let result = call_tool_named(&client, "search", "async () => 'ignored'").await;

            let text = call_text(&result);
            assert!(text.contains("--- TRUNCATED ---"), "{text:?}");
            assert!(text.contains("Response was ~6,255 tokens"), "{text:?}");
        }

        #[tokio::test]
        async fn should_preserve_external_refs_and_surface_missing_internal_refs_as_undefined() {
            let spec_with_refs = to_map(json!({
                "openapi": "3.0.0",
                "info": {"title": "Refs", "version": "1"},
                "paths": {
                    "/external": {"get": {"responses": {"200": {"content": {"application/json": {
                        "schema": {"$ref": "schemas/external.json#/Thing"}
                    }}}}}},
                    "/missing": {"get": {"responses": {"200": {"content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/Missing"}
                    }}}}}}
                },
                "components": {"schemas": {}}
            }));
            let (client, _served) =
                connect_client(server_for(spec_with_refs, empty_request())).await;

            let result = call_tool_named(
                &client,
                "search",
                r#"async () => {
          const spec = await codemode.spec();
          return {
            external: spec.paths["/external"].get.responses["200"].content["application/json"].schema,
            missing: String(spec.paths["/missing"].get.responses["200"].content["application/json"].schema)
          };
        }"#,
            )
            .await;

            assert_eq!(
                parsed(&result),
                json!({
                    "external": {"$ref": "schemas/external.json#/Thing"},
                    "missing": "undefined"
                })
            );
        }

        #[tokio::test]
        async fn should_mark_circular_refs_without_recursing_forever() {
            let spec_with_cycle = to_map(json!({
                "openapi": "3.0.0",
                "info": {"title": "Cycle", "version": "1"},
                "paths": {"/nodes": {"get": {"responses": {"200": {"content": {"application/json": {
                    "schema": {"$ref": "#/components/schemas/Node"}
                }}}}}}},
                "components": {"schemas": {"Node": {
                    "type": "object",
                    "properties": {"child": {"$ref": "#/components/schemas/Node"}}
                }}}
            }));
            let (client, _served) =
                connect_client(server_for(spec_with_cycle, empty_request())).await;

            let result = call_tool_named(
                &client,
                "search",
                r#"async () => {
          const spec = await codemode.spec();
          return spec.paths["/nodes"].get.responses["200"].content["application/json"].schema.properties.child;
        }"#,
            )
            .await;

            assert_eq!(
                parsed(&result),
                json!({"$circular": "#/components/schemas/Node"})
            );
        }

        #[tokio::test]
        async fn should_reuse_ref_resolution_work_without_sharing_mutable_objects() {
            let get_shared = json!({"get": {"responses": {"200": {"content": {"application/json": {
                "schema": {"$ref": "#/components/schemas/Shared"}
            }}}}}});
            let spec_with_shared_ref = to_map(json!({
                "openapi": "3.0.0",
                "info": {"title": "Shared", "version": "1"},
                "paths": {"/a": get_shared.clone(), "/b": get_shared},
                "components": {"schemas": {"Shared": {
                    "type": "object",
                    "properties": {"id": {"type": "string"}}
                }}}
            }));
            let (client, _served) =
                connect_client(server_for(spec_with_shared_ref, empty_request())).await;

            let result = call_tool_named(
                &client,
                "search",
                r#"async () => {
          const spec = await codemode.spec();
          const a = spec.paths["/a"].get.responses["200"].content["application/json"].schema;
          const b = spec.paths["/b"].get.responses["200"].content["application/json"].schema;
          a.properties.id.type = "number";
          return { sameObject: a === b, bType: b.properties.id.type };
        }"#,
            )
            .await;

            assert_eq!(
                parsed(&result),
                json!({"sameObject": false, "bType": "string"})
            );
        }

        #[tokio::test]
        async fn search_should_resolve_large_specs_inside_the_sandbox_instead_of_crossing_rpc_pre_expanded()
         {
            // Rust port: there is no RPC boundary here (the spec goes into the
            // sandbox as JSON in its source), so this checks only the result.
            let (client, _served) = connect_client(server_for(
                build_referenced_open_api_spec(2000, 200),
                empty_request(),
            ))
            .await;

            let result = call_tool_named(
                &client,
                "search",
                "async () => { const spec = await codemode.spec(); return Object.keys(spec.paths).length; }",
            )
            .await;

            assert_eq!(call_text(&result), "2000");
        }

        // Rust port: extra tests (not in mcp.test.ts)

        #[tokio::test]
        async fn name_version_and_description_options_apply() {
            let server = open_api_mcp_server(OpenApiMcpServerOptions {
                spec: sample_spec(),
                executor: executor(),
                request: empty_request(),
                name: Some("petstore".to_string()),
                version: Some("2.3.4".to_string()),
                description: Some("Extra notes.".to_string()),
            });
            let (client, _served) = connect_client(server).await;

            let info = client.peer_info().and_then(|i| i.server_info.clone());
            assert_eq!(
                info.as_ref().map(|i| (i.name.as_str(), i.version.as_str())),
                Some(("petstore", "2.3.4"))
            );
            let description = tool_description(&client, "execute")
                .await
                .unwrap_or_default();
            assert!(
                description.ends_with("}\n\nExtra notes."),
                "{description:?}"
            );
            let search = tool_description(&client, "search")
                .await
                .unwrap_or_default();
            assert!(!search.contains("Extra notes."));
        }

        #[test]
        fn the_sandbox_code_escapes_less_than_in_the_spec_and_only_search_omits_request() {
            let spec = to_map(json!({"openapi": "3.0.0", "paths": {}, "x": "</script>"}));
            let search = create_open_api_sandbox_code("async () => 1", &spec, false);
            let execute = create_open_api_sandbox_code("async () => 1", &spec, true);
            assert!(search.contains(r#""x":"\u003c/script>""#));
            assert!(!search.contains("</script>"));
            assert!(
                search.contains("(__rawSpec, __rawSpec))\n};\nreturn await (async () => 1)();\n}")
            );
            assert!(execute.contains(
                "(__rawSpec, __rawSpec)),\n  request: async (options) => await __openapiHost.request(options)\n};\n"
            ));
        }

        #[tokio::test]
        async fn calling_an_unknown_tool_or_without_code_is_an_error() {
            let (client, _served) =
                connect_client(server_for(sample_spec(), empty_request())).await;

            let unknown = client.call_tool(CallToolRequestParams::new("nope")).await;
            assert!(unknown.is_err());
            let no_code = client.call_tool(CallToolRequestParams::new("search")).await;
            assert!(no_code.is_err());
        }
    }
}
