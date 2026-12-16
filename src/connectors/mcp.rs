//! Port of packages/codemode/src/connectors/mcp.ts (codemode 0.5.9, 4d40001).
//!
//! Connector backed by an MCP connection. Each MCP tool becomes one entry in
//! the tools record, executing through the connection's `call_tool`.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::OnceCell;

use super::base::{
    CodemodeConnector, ConnectorState, ConnectorTool, ConnectorTools, connector_execute,
    describe_base,
};
use super::types::ConnectorDescription;
use crate::executor_types::BoxFuture;
use crate::json_schema_types::{js_to_string, truthy};
use crate::utils::sanitize_tool_name;

// Rust port: the TypeScript `CallToolResult` type is not declared. The result
// of `call_tool` is the raw result as a JSON `Value`, read by key in
// `unwrap_mcp_result`.

/// Structural tool shape shared by MCP SDK v1 and v2.
// Rust port: the `[key: string]: unknown` index signature is dropped: extra
// fields have no Rust representation, and the connector never reads them.
// `inputSchema` and `outputSchema` are JSON Schema as `Value`.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

/// Structural boundary compatible with both the legacy and v2 MCP clients.
// Rust port: the interface is a trait. The optional members (`name`,
// `instructions`, `tools`, `fetchTools`) are methods defaulting to `None`.
// TypeScript's nested `client.callTool(...)` is collapsed into `call_tool`: the
// `client` object is a structural-typing artefact. `arguments` stays the
// unchecked value (TypeScript casts `args as Record<string, unknown>`), with
// `undefined` as `None`; the result is the raw CallToolResult as a `Value`.
// Rust port: not ported: an rmcp-backed implementation, which Code Mode does
// not have either.
pub trait McpConnectionLike: Send + Sync {
    fn name(&self) -> Option<String> {
        None
    }

    fn instructions(&self) -> Option<String> {
        None
    }

    fn tools(&self) -> Option<Vec<McpTool>> {
        None
    }

    /// The optional `fetchTools`: `None` when the connection has none.
    fn fetch_tools(&self) -> Option<BoxFuture<'_, Result<Vec<McpTool>, String>>> {
        None
    }

    fn call_tool(
        &self,
        name: &str,
        arguments: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, String>>;
}

// Rust port: `x ?? ""` joined by `Array.prototype.join`, which turns null and
// undefined into "" and anything else into `String(x)`.
fn join_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(other) => js_to_string(other),
    }
}

fn is_text_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("text")
}

// Rust port: where TypeScript would throw a TypeError (a `content` that is not
// an array, or an item that is not an object), the content counts as absent
// (a non-array) or the item as not text. `JSON.parse` is `serde_json`; the
// differences are noted on `mcp::unwrap_mcp_result`: numbers outside the f64
// range (`1e400` is `Infinity` in JavaScript, but serde_json rejects it, so
// the text comes back as a string), huge integers keeping every digit, and
// nesting deeper than 128 levels failing. A `result` that is not an object has
// no keys, so it is returned whole.
// Rust port: `toolResult !== undefined` is "the key is present", so a `null`
// `toolResult` is returned; `structuredContent != null` is present and not
// `null`.
fn unwrap_mcp_result(result: &Value) -> Result<Value, String> {
    if let Some(tool_result) = result.get("toolResult") {
        return Ok(tool_result.clone());
    }
    let content: Option<&Vec<Value>> = result.get("content").and_then(Value::as_array);
    if result.get("isError").is_some_and(truthy) {
        let msg = content
            .map(|items| {
                items
                    .iter()
                    .filter(|c| is_text_item(c))
                    .map(|c| join_text(c.get("text")))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        return Err(if msg.is_empty() {
            "Tool call failed".to_string()
        } else {
            msg
        });
    }
    if let Some(structured) = result.get("structuredContent")
        && !structured.is_null()
    {
        return Ok(structured.clone());
    }
    let all_text = content.is_some_and(|items| !items.is_empty() && items.iter().all(is_text_item));
    let Some(items) = content.filter(|_| all_text) else {
        return Ok(result.clone());
    };
    let text = items
        .iter()
        .map(|c| join_text(c.get("text")))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)))
}

/// Connector backed by an MCP connection. Each MCP tool becomes one entry in
/// the tools record, executing through `connection.call_tool()`.
///
/// Implement `create_connection()` on a type, and wrap it in a
/// `McpConnectorHost`. To mark a derived tool as requiring approval or to
/// attach a revert, override the `tool(name, t)` decoration hook.
// Rust port: the abstract class is a trait, which its subclass implements. A
// trait cannot hold the cached connection, nor be a `CodemodeConnector` for
// every implementer (`OpenApiConnector` needs the same, and two blanket impls
// of `CodemodeConnector` would overlap), so `McpConnectorHost` holds them and
// implements `CodemodeConnector` for it. `createConnection` may return a
// promise or a plain value in TypeScript; here it is always a future. The
// `protected` methods are all public.
// Rust port: not ported: the `Env` and `Props` generics and the constructor,
// which are Workers-only.
pub trait McpConnector: Send + Sync + 'static {
    fn name(&self) -> String;

    fn instructions(&self) -> Option<String> {
        None
    }

    /// Decoration hook; see `CodemodeConnector::tool`.
    fn tool(&self, _name: &str, t: ConnectorTool) -> ConnectorTool {
        t
    }

    fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>>;

    fn tool_name(&self, tool: &McpTool) -> String {
        sanitize_tool_name(&tool.name)
    }
}

/// An `McpConnector` made into a `CodemodeConnector`: it holds the cached
/// connection and the base class's state.
pub struct McpConnectorHost<T: McpConnector> {
    inner: T,
    state: ConnectorState,
    // Rust port: TypeScript's `#connectionPromise ??=`. Like it, the cell
    // keeps a failure forever.
    connection: OnceCell<Result<Arc<dyn McpConnectionLike>, String>>,
}

impl<T: McpConnector> McpConnectorHost<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            state: ConnectorState::default(),
            connection: OnceCell::new(),
        }
    }

    // Cached connection
    pub fn get_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
        Box::pin(async move {
            self.connection
                .get_or_init(|| self.inner.create_connection())
                .await
                .clone()
        })
    }

    async fn fetch_tools(&self) -> Result<Vec<McpTool>, String> {
        let connection = self.get_connection().await?;
        if let Some(tools) = connection.tools()
            && !tools.is_empty()
        {
            return Ok(tools);
        }
        if let Some(fetch) = connection.fetch_tools() {
            return fetch.await;
        }
        Ok(Vec::new())
    }
}

impl<T: McpConnector> CodemodeConnector for McpConnectorHost<T> {
    fn name(&self) -> String {
        self.inner.name()
    }

    fn instructions(&self) -> Option<String> {
        self.inner.instructions()
    }

    fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
        self.inner.tool(name, t)
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    fn describe(&self) -> BoxFuture<'_, Result<ConnectorDescription, String>> {
        Box::pin(async move {
            let mut desc = describe_base(self).await?;
            let connection = self.get_connection().await?;
            if let Some(connection_instructions) = connection.instructions()
                && !connection_instructions.is_empty()
            {
                let parts: Vec<String> = [Some(connection_instructions), desc.instructions.take()]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect();
                desc.instructions = Some(parts.join("\n\n"));
            }
            Ok(desc)
        })
    }

    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        Box::pin(async move {
            let connection = self.get_connection().await?;
            let mcp_tools = self.fetch_tools().await?;
            let mut out = ConnectorTools::new();
            let mut sources: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for tool in mcp_tools {
                let name = self.inner.tool_name(&tool);
                if let Some(existing) = sources.get(&name) {
                    return Err(format!(
                        "MCP tools \"{existing}\" and \"{}\" on {} both \
                         map to \"{name}\". Override toolName() to disambiguate.",
                        tool.name,
                        self.name()
                    ));
                }
                sources.insert(name.clone(), tool.name.clone());
                // Rust port: TypeScript calls `this.getConnection()` inside
                // `execute`, but that is the same cached promise `tools()`
                // already resolved, so capturing the result behaves the same.
                let execute_connection = connection.clone();
                let tool_name = tool.name.clone();
                out.insert(
                    name,
                    ConnectorTool {
                        description: tool.description,
                        input_schema: Some(tool.input_schema),
                        output_schema: tool.output_schema,
                        requires_approval: false,
                        replay: None,
                        execute: connector_execute(move |args, _ctx| {
                            let connection = execute_connection.clone();
                            let tool_name = tool_name.clone();
                            async move {
                                let result = connection.call_tool(&tool_name, args).await?;
                                unwrap_mcp_result(&result)
                            }
                        }),
                        revert: None,
                    },
                );
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.into(),
            description: None,
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }

    // A connection with canned members; `call_tool` records its calls and
    // answers with `result`.
    #[derive(Default)]
    struct Conn {
        instructions: Option<String>,
        tools: Option<Vec<McpTool>>,
        fetched: Option<Vec<McpTool>>,
        result: Value,
        calls: Mutex<Vec<(String, Option<Value>)>>,
    }

    impl McpConnectionLike for Conn {
        fn instructions(&self) -> Option<String> {
            self.instructions.clone()
        }
        fn tools(&self) -> Option<Vec<McpTool>> {
            self.tools.clone()
        }
        fn fetch_tools(&self) -> Option<BoxFuture<'_, Result<Vec<McpTool>, String>>> {
            let fetched = self.fetched.clone()?;
            Some(Box::pin(async move { Ok(fetched) }))
        }
        fn call_tool(
            &self,
            name: &str,
            arguments: Option<Value>,
        ) -> BoxFuture<'_, Result<Value, String>> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((name.to_string(), arguments));
            }
            let result = self.result.clone();
            Box::pin(async move { Ok(result) })
        }
    }

    struct Dup {
        name: &'static str,
        conn: Arc<Conn>,
        creates: Arc<AtomicUsize>,
        failure: Option<&'static str>,
        keep_names: bool,
    }

    impl Dup {
        fn new(conn: Conn) -> Self {
            Dup {
                name: "dup",
                conn: Arc::new(conn),
                creates: Arc::new(AtomicUsize::new(0)),
                failure: None,
                keep_names: false,
            }
        }
    }

    impl McpConnector for Dup {
        fn name(&self) -> String {
            self.name.into()
        }
        fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
            self.creates.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match self.failure {
                    Some(message) => Err(message.to_string()),
                    None => {
                        let conn: Arc<dyn McpConnectionLike> = self.conn.clone();
                        Ok(conn)
                    }
                }
            })
        }
        fn tool_name(&self, tool: &McpTool) -> String {
            if self.keep_names {
                tool.name.clone()
            } else {
                sanitize_tool_name(&tool.name)
            }
        }
    }

    fn calls(conn: &Conn) -> Vec<(String, Option<Value>)> {
        conn.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }

    // Runs one tool call through a host whose connection answers `result`.
    async fn unwrapped(result: Value) -> Result<Value, String> {
        let host = McpConnectorHost::new(Dup::new(Conn {
            tools: Some(vec![tool("t")]),
            result,
            ..Conn::default()
        }));
        host.execute_tool("t", None, None).await
    }

    mod mcp_connector {
        use super::*;

        #[tokio::test]
        async fn throws_when_two_mcp_tool_names_sanitize_to_the_same_identifier() {
            let host = McpConnectorHost::new(Dup::new(Conn {
                // `callTool: vi.fn()` is never called.
                tools: Some(vec![tool("foo-bar"), tool("foo_bar")]),
                ..Conn::default()
            }));
            let err = host.describe().await.expect_err("should throw");
            assert!(
                err.contains(
                    "MCP tools \"foo-bar\" and \"foo_bar\" on dup both map to \"foo_bar\""
                ),
                "{err}"
            );
        }
    }

    // Rust port: extra tests (not in connectors.test.ts)

    #[tokio::test]
    async fn execute_calls_with_the_original_name_and_passes_arguments() {
        let host = McpConnectorHost::new(Dup::new(Conn {
            tools: Some(vec![tool("foo-bar")]),
            result: json!({"toolResult": 1}),
            ..Conn::default()
        }));
        let conn = host.inner.conn.clone();
        let args = json!({"a": [1, "x"]});
        let out = host.execute_tool("foo_bar", Some(args.clone()), None).await;
        assert_eq!(out, Ok(json!(1)));
        host.execute_tool("foo_bar", None, None).await.ok();
        assert_eq!(
            calls(&conn),
            vec![
                ("foo-bar".to_string(), Some(args)),
                ("foo-bar".into(), None)
            ]
        );
    }

    #[tokio::test]
    async fn unwrap_tool_result_wins_even_when_null() {
        assert_eq!(
            unwrapped(json!({"toolResult": {"k": 1}, "isError": true})).await,
            Ok(json!({"k": 1}))
        );
        assert_eq!(
            unwrapped(json!({"toolResult": null})).await,
            Ok(Value::Null)
        );
    }

    #[tokio::test]
    async fn unwrap_is_error_with_text() {
        let result = json!({"isError": true, "content": [
            {"type": "text", "text": "a"}, {"type": "image"}, {"type": "text"},
            {"type": "text", "text": null}, {"type": "text", "text": 5}]});
        assert_eq!(unwrapped(result).await, Err("a\n\n\n5".to_string()));
    }

    #[tokio::test]
    async fn unwrap_is_error_without_text() {
        for result in [
            json!({"isError": true}),
            json!({"isError": 1, "content": []}),
            json!({"isError": true, "content": [{"type": "image"}]}),
            json!({"isError": true, "content": "oops"}),
            json!({"isError": true, "content": [{"type": "text", "text": ""}]}),
        ] {
            assert_eq!(unwrapped(result).await, Err("Tool call failed".into()));
        }
        // A falsy `isError` is not an error.
        assert_eq!(
            unwrapped(json!({"isError": 0, "structuredContent": 7})).await,
            Ok(json!(7))
        );
    }

    #[tokio::test]
    async fn unwrap_structured_content() {
        let result =
            json!({"structuredContent": {"a": 1}, "content": [{"type": "text", "text": "9"}]});
        assert_eq!(unwrapped(result).await, Ok(json!({"a": 1})));
        // `null` structuredContent falls through to the content.
        let result = json!({"structuredContent": null, "content": [{"type": "text", "text": "9"}]});
        assert_eq!(unwrapped(result).await, Ok(json!(9)));
    }

    #[tokio::test]
    async fn unwrap_all_text_json() {
        let result = json!({"content": [
            {"type": "text", "text": "{\"a\":"}, {"type": "text", "text": "1}"}]});
        assert_eq!(unwrapped(result).await, Ok(json!({"a": 1})));
    }

    #[tokio::test]
    async fn unwrap_all_text_non_json() {
        let result = json!({"content": [
            {"type": "text", "text": "hello"}, {"type": "text"}, {"type": "text", "text": "x"}]});
        assert_eq!(unwrapped(result).await, Ok(json!("hello\n\nx")));
    }

    #[tokio::test]
    async fn unwrap_mixed_content_is_returned_whole() {
        let result =
            json!({"content": [{"type": "text", "text": "a"}, {"type": "image", "data": "x"}]});
        assert_eq!(unwrapped(result.clone()).await, Ok(result));
    }

    #[tokio::test]
    async fn unwrap_empty_content_is_returned_whole() {
        for result in [
            json!({"content": []}),
            json!({}),
            json!({"content": "text"}),
            json!({"content": null}),
        ] {
            assert_eq!(unwrapped(result.clone()).await, Ok(result));
        }
    }

    #[tokio::test]
    async fn describe_prepends_the_connection_instructions() {
        let conn = |instructions: Option<&str>| Conn {
            instructions: instructions.map(Into::into),
            tools: Some(vec![tool("t")]),
            ..Conn::default()
        };
        struct WithInstructions(Dup);
        impl McpConnector for WithInstructions {
            fn name(&self) -> String {
                self.0.name()
            }
            fn instructions(&self) -> Option<String> {
                Some("mine".into())
            }
            fn create_connection(
                &self,
            ) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
                self.0.create_connection()
            }
        }
        let host = McpConnectorHost::new(WithInstructions(Dup::new(conn(Some("theirs")))));
        let desc = host.describe().await;
        assert_eq!(
            desc.map(|d| d.instructions),
            Ok(Some("theirs\n\nmine".to_string()))
        );
        // Empty connection instructions are dropped, leaving the connector's.
        let host = McpConnectorHost::new(WithInstructions(Dup::new(conn(Some("")))));
        assert_eq!(
            host.describe().await.map(|d| d.instructions),
            Ok(Some("mine".to_string()))
        );
        // Without the connector's own, the connection's stand alone.
        let host = McpConnectorHost::new(Dup::new(conn(Some("theirs"))));
        assert_eq!(
            host.describe().await.map(|d| d.instructions),
            Ok(Some("theirs".to_string()))
        );
        let host = McpConnectorHost::new(Dup::new(conn(None)));
        assert_eq!(host.describe().await.map(|d| d.instructions), Ok(None));
    }

    #[tokio::test]
    async fn tools_come_from_the_connection_then_fetch_tools_then_nothing() {
        let names = |conn: Conn| async move {
            let host = McpConnectorHost::new(Dup::new(conn));
            let tools = host.tools().await;
            tools.map(|t| t.keys().cloned().collect::<Vec<_>>())
        };
        let from_tools = Conn {
            tools: Some(vec![tool("a")]),
            fetched: Some(vec![tool("b")]),
            ..Conn::default()
        };
        assert_eq!(names(from_tools).await, Ok(vec!["a".to_string()]));
        // An empty `tools` falls back to `fetch_tools`.
        let from_fetch = Conn {
            tools: Some(vec![]),
            fetched: Some(vec![tool("b")]),
            ..Conn::default()
        };
        assert_eq!(names(from_fetch).await, Ok(vec!["b".to_string()]));
        assert_eq!(names(Conn::default()).await, Ok(Vec::<String>::new()));
    }

    #[tokio::test]
    async fn create_connection_runs_once() {
        let host = McpConnectorHost::new(Dup::new(Conn {
            tools: Some(vec![tool("t")]),
            result: json!({"toolResult": 1}),
            ..Conn::default()
        }));
        host.describe().await.ok();
        for _ in 0..3 {
            host.execute_tool("t", None, None).await.ok();
        }
        assert_eq!(host.inner.creates.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_create_connection_is_cached() {
        let mut dup = Dup::new(Conn::default());
        dup.failure = Some("no server");
        let host = McpConnectorHost::new(dup);
        assert_eq!(host.describe().await.err(), Some("no server".to_string()));
        assert_eq!(host.get_connection().await.err(), Some("no server".into()));
        assert_eq!(host.inner.creates.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_tool_name_override_disambiguates_the_collision() {
        let mut dup = Dup::new(Conn {
            tools: Some(vec![tool("foo-bar"), tool("foo_bar")]),
            ..Conn::default()
        });
        dup.keep_names = true;
        let host = McpConnectorHost::new(dup);
        let desc = host.describe().await;
        assert_eq!(
            desc.map(|d| d.descriptors.keys().cloned().collect::<Vec<_>>()),
            Ok(vec!["foo-bar".to_string(), "foo_bar".to_string()])
        );
    }

    #[tokio::test]
    async fn the_host_works_as_a_dyn_codemode_connector() {
        let connector: Arc<dyn CodemodeConnector> =
            Arc::new(McpConnectorHost::new(Dup::new(Conn {
                tools: Some(vec![tool("t")]),
                result: json!({"content": [{"type": "text", "text": "[1]"}]}),
                ..Conn::default()
            })));
        assert_eq!(connector.name(), "dup");
        assert_eq!(
            connector.execute_tool("t", None, None).await,
            Ok(json!([1]))
        );
    }
}
