//! A small MCP server for trying ptc and for its end-to-end tests.
//!
//! Tools: `add` (structured result), `list-items` (JSON text, hyphenated name)
//! and `fail` (an error reply).

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
struct AddArgs {
    /// First number.
    a: f64,
    /// Second number.
    b: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListArgs {
    /// Only items starting with this.
    #[serde(default)]
    prefix: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NoArgs {}

#[derive(Clone)]
struct Demo;

#[tool_router]
impl Demo {
    #[tool(description = "Add two numbers.")]
    async fn add(&self, Parameters(a): Parameters<AddArgs>) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::structured(
            serde_json::json!({ "sum": a.a + a.b }),
        ))
    }

    #[tool(
        name = "list-items",
        description = "List inventory items, optionally by prefix."
    )]
    async fn list_items(
        &self,
        Parameters(a): Parameters<ListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let items: Vec<_> = ["apple", "apricot", "banana", "cherry"]
            .iter()
            .filter(|i| i.starts_with(&a.prefix))
            .enumerate()
            .map(
                |(i, name)| serde_json::json!({ "id": i + 1, "name": name, "stock": (i + 1) * 10 }),
            )
            .collect();
        Ok(CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string(&items).unwrap(),
        )]))
    }

    #[tool(description = "Always fails.")]
    async fn fail(&self, Parameters(_): Parameters<NoArgs>) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::error(vec![ContentBlock::text(
            "out of stock",
        )]))
    }
}

#[tool_handler]
impl ServerHandler for Demo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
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
