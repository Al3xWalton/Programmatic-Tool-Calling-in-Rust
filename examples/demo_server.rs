//! A small stdio MCP server for trying ptc and for its end-to-end tests.
//!
//! Tools: `add` ({a, b}: structured sum plus text), `greet` ({name}: text)
//! and `fail` (an error result).

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, ServiceExt};
use serde_json::{Map, Value, json};

struct Demo;

fn schema(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

impl ServerHandler for Demo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![
            Tool::new(
                "add",
                "Add two numbers.",
                schema(json!({
                    "type": "object",
                    "properties": {
                        "a": {"type": "number", "description": "First number."},
                        "b": {"type": "number", "description": "Second number."}
                    },
                    "required": ["a", "b"]
                })),
            ),
            Tool::new(
                "greet",
                "Greet someone by name.",
                schema(json!({
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"]
                })),
            ),
            Tool::new(
                "fail",
                "Always fails.",
                schema(json!({"type": "object", "properties": {}})),
            ),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arg = |key: &str| request.arguments.as_ref().and_then(|a| a.get(key));
        let result = match &*request.name {
            "add" => match (
                arg("a").and_then(Value::as_f64),
                arg("b").and_then(Value::as_f64),
            ) {
                (Some(a), Some(b)) => CallToolResult::structured(json!({ "sum": a + b })),
                _ => return Err(ErrorData::invalid_params("add needs numbers a and b", None)),
            },
            "greet" => match arg("name").and_then(Value::as_str) {
                Some(name) => {
                    CallToolResult::success(vec![ContentBlock::text(format!("Hello, {name}!"))])
                }
                None => return Err(ErrorData::invalid_params("greet needs a name", None)),
            },
            "fail" => CallToolResult::error(vec![ContentBlock::text("demo failure")]),
            other => {
                return Err(ErrorData::invalid_params(
                    format!("no tool named {other}"),
                    None,
                ));
            }
        };
        Ok(result.into())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    Demo.serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
