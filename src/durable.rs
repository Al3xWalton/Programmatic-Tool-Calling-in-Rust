//! The durable server: `ptc serve --durable` serves Code Mode's durable proxy
//! tool, `code`, over MCP.
//!
//! The binary's own glue, not a port. The tool's description and input schema
//! come from the runtime handle's tool (Code Mode's `buildDescription` text
//! and `proxyJsonSchema`); a call runs the handle's `execute`. Each run is
//! recorded in the runtime directory's SQLite database.

use std::sync::Arc;

use ptc::js::json_stringify;
use ptc::proxy_tool::{CodemodeTool, ProxyToolInputSchema};
use ptc::runtime_handle::CodemodeRuntimeHandle;
use ptc::{ProxyToolInput, ProxyToolOutput};
use rmcp::RoleServer;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig as ServerInfoConfig, Tool,
};
use rmcp::service::RequestContext;
use serde_json::{Map, Value};

/// Serves one tool, `code`, over a durable runtime.
pub struct DurableServer {
    handle: Arc<dyn CodemodeRuntimeHandle>,
    tool: Tool,
}

impl DurableServer {
    /// Reads the tool's description and input schema from the handle.
    pub fn new(handle: Arc<dyn CodemodeRuntimeHandle>) -> Result<Self, String> {
        let codemode_tool = handle.tool(None)?;
        let schema = match codemode_tool.input_schema.json_schema() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let tool = Tool::new("code", codemode_tool.description.clone(), schema);
        Ok(DurableServer { handle, tool })
    }

    async fn run(&self, arguments: Option<Map<String, Value>>) -> CallToolResult {
        let input =
            match ProxyToolInputSchema.validate(&Value::Object(arguments.unwrap_or_default())) {
                Ok(input) => input,
                Err(issues) => {
                    let problems: Vec<&str> = issues.iter().map(|i| i.message.as_str()).collect();
                    return tool_error(format!(
                        "Invalid arguments for tool code: {}",
                        problems.join("; ")
                    ));
                }
            };
        shape(
            self.handle
                .execute(ProxyToolInput { code: input.code })
                .await,
        )
    }
}

fn tool_error(message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message)])
}

/// Turns a run's outcome into the MCP result. The text is the JSON of the
/// model-facing output (the audit-only `calls` log is dropped), and `isError`
/// is set only for `status: "error"`. A thrown error is a tool error with its
/// message, as `code_mcp_server` reports one.
fn shape(outcome: Result<ProxyToolOutput, String>) -> CallToolResult {
    let output = match outcome {
        Ok(output) => output,
        Err(message) => return tool_error(format!("Error: {message}")),
    };
    let is_error = matches!(output, ProxyToolOutput::Error { .. });
    let value = match serde_json::to_value(&output) {
        Ok(value) => CodemodeTool::to_model_output(&value).value,
        Err(e) => return tool_error(format!("Error: {e}")),
    };
    // `json_stringify`, not serde: numbers print as JavaScript prints them.
    let content = vec![ContentBlock::text(json_stringify(&value))];
    if is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

impl ServerHandler for DurableServer {
    fn get_info(&self) -> ServerInfoConfig {
        ServerInfoConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ptc", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![self.tool.clone()]))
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
        Ok(self.run(request.arguments).await.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ptc::PendingAction;
    use serde_json::json;

    fn text_of(result: &CallToolResult) -> Value {
        let v = serde_json::to_value(result).unwrap_or_default();
        let text = v["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    fn is_error(result: &CallToolResult) -> bool {
        serde_json::to_value(result).unwrap_or_default()["isError"]
            .as_bool()
            .unwrap_or(false)
    }

    #[test]
    fn a_completed_run_is_a_success_without_the_calls_log() {
        let result = shape(Ok(ProxyToolOutput::Completed {
            execution_id: "e1".into(),
            result: Some(json!(3)),
            logs: None,
            calls: Some(vec![]),
        }));
        assert!(!is_error(&result));
        assert_eq!(
            text_of(&result),
            json!({"status": "completed", "executionId": "e1", "result": 3})
        );
    }

    #[test]
    fn an_error_run_sets_is_error() {
        let result = shape(Ok(ProxyToolOutput::Error {
            execution_id: "e2".into(),
            error: "boom".into(),
            logs: Some(vec!["hi".into()]),
            calls: None,
        }));
        assert!(is_error(&result));
        assert_eq!(
            text_of(&result),
            json!({"status": "error", "executionId": "e2", "error": "boom", "logs": ["hi"]})
        );
    }

    #[test]
    fn a_paused_run_is_not_an_error() {
        let result = shape(Ok(ProxyToolOutput::Paused {
            execution_id: "e3".into(),
            pending: Vec::<PendingAction>::new(),
            calls: None,
        }));
        assert!(!is_error(&result));
        assert_eq!(text_of(&result)["status"], "paused");
    }

    #[test]
    fn a_thrown_error_is_a_tool_error_with_its_message() {
        let result = shape(Err("no such runtime".into()));
        assert!(is_error(&result));
        assert_eq!(text_of(&result), json!("Error: no such runtime"));
    }
}
