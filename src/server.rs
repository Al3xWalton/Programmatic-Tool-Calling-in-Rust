//! ptc as an MCP server, the way Claude Code and Codex use it.
//!
//! The model gets a handful of tools: find tools (`search`), read their
//! signatures (`describe`), run a script that calls them (`execute`), and keep
//! scripts worth reusing (`save_script`, `list_scripts`, `run_script`,
//! `delete_script`). Only a script's return value and logs come back into the
//! model's context, not every intermediate tool result.

use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::engine::{self, Outcome};
use crate::host::Host;
use crate::scripts::ScriptMeta;

/// Default and maximum time one execution may take.
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 1_800_000;
/// Most characters of a result returned to the model.
const MAX_RESULT_CHARS: usize = 100_000;

const INSTRUCTIONS: &str = r#"ptc runs JavaScript that calls your MCP tools and command-line programs, and returns only what the script returns. Use it instead of making many separate tool calls.

Workflow:
1. search("what you need") to find tools across all connected MCP servers; search("") lists namespaces.
2. describe(["namespace.tool", ...]) to get their TypeScript signatures.
3. execute(code) with a script that calls them. The code is the body of an async function: use await, loops, Promise.all, and `return` the small result you need.

Inside scripts:
- MCP tools: `await github.list_issues({ owner, repo })` (one namespace per server; arguments are one object). Results are parsed JSON when the tool returns JSON, otherwise text.
- Programs on PATH: `await cli.git(["log", "-5", "--oneline"])` or `await cli.run("gh", ["pr", "list"], { cwd })`, and `await cli.sh("ls | wc -l")` for a shell line. Each returns { code, ok, stdout, stderr } and does not throw on a non-zero exit.
- Saved scripts: `await scripts.name(args)`. `args` holds the input passed to execute or run_script.
- `console.log` output comes back with the result. `sleep(ms)` and `setTimeout` work. There is no fetch, require or file system access except through tools and cli.

Return only what you need: filter and summarise inside the script. When a script works and is likely to be reused, save it with save_script and run it later with run_script."#;

/// The MCP server.
#[derive(Clone)]
pub struct PtcServer {
    host: Arc<Host>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchArgs {
    /// Words describing the tools you need, e.g. "create github issue". Empty lists the namespaces.
    #[serde(default)]
    query: String,
    /// Most results to return (default 20).
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DescribeArgs {
    /// Tools as "namespace.tool", or a bare "namespace" for all of its tools.
    names: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ExecuteArgs {
    /// JavaScript: the body of an async function (use await and return), or an async arrow function taking `args`.
    code: String,
    /// Input for the script, available as `args`.
    #[serde(default)]
    args: Option<Value>,
    /// Time limit in milliseconds (default 120000).
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SaveScriptArgs {
    /// Name, a JavaScript identifier (letters, digits, _). Saving an existing name replaces it.
    name: String,
    /// What the script does and what it returns.
    description: String,
    /// The script, written as for execute; it reads its input from `args`.
    code: String,
    /// The `args` it expects, e.g. "{ repo: string, days?: number }".
    #[serde(default)]
    args: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RunScriptArgs {
    /// The saved script's name.
    name: String,
    /// Input for the script, available as `args`.
    #[serde(default)]
    args: Option<Value>,
    /// Time limit in milliseconds (default 120000).
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NameArgs {
    /// The saved script's name.
    name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NoArgs {}

fn text(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s.into())])
}

fn error(s: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(s.into())])
}

/// Formats an execution for the model: the result first, then logs.
pub fn render(o: &Outcome) -> (bool, String) {
    let mut out = String::new();
    if o.ok {
        let mut result = serde_json::to_string_pretty(&o.result).unwrap_or_default();
        if result.chars().count() > MAX_RESULT_CHARS {
            result = format!(
                "{}\n[ptc: result cut at {MAX_RESULT_CHARS} characters; return less]",
                result.chars().take(MAX_RESULT_CHARS).collect::<String>()
            );
        }
        out.push_str(&result);
    } else {
        out.push_str(&format!(
            "Error: {}",
            o.error.as_deref().unwrap_or("unknown")
        ));
    }
    if !o.logs.is_empty() {
        out.push_str("\n\nLogs:\n");
        out.push_str(&o.logs.join("\n"));
    }
    out.push_str(&format!("\n\n({} calls, {} ms)", o.calls, o.elapsed_ms));
    (o.ok, out)
}

fn timeout(ms: Option<u64>) -> Duration {
    Duration::from_millis(ms.unwrap_or(DEFAULT_TIMEOUT_MS).clamp(1, MAX_TIMEOUT_MS))
}

#[tool_router]
impl PtcServer {
    /// A server over `host`.
    pub fn new(host: Arc<Host>) -> Self {
        Self { host }
    }

    #[tool(
        description = "Find tools to call from a script, across all connected MCP servers. An empty query lists namespaces. Follow with describe."
    )]
    async fn search(
        &self,
        Parameters(a): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let catalog = self.host.upstreams.catalog().await;
        Ok(text(
            catalog.search(&a.query, a.limit.unwrap_or(20).clamp(1, 200)),
        ))
    }

    #[tool(
        description = "TypeScript signatures and docs for tools (\"namespace.tool\") or whole namespaces, to write a script against."
    )]
    async fn describe(
        &self,
        Parameters(a): Parameters<DescribeArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let catalog = self.host.upstreams.catalog().await;
        Ok(text(catalog.describe(&a.names)))
    }

    #[tool(
        description = "Run JavaScript that calls MCP tools (namespace.tool({...})), programs on PATH (cli.git([...]), cli.sh(\"...\")) and saved scripts (scripts.name(args)). Returns only the script's return value and console output. Use it to chain several tool calls in one step."
    )]
    async fn execute(
        &self,
        Parameters(a): Parameters<ExecuteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let catalog = self.host.upstreams.catalog().await;
        let outcome = engine::execute(
            self.host.clone(),
            catalog,
            a.code,
            a.args.unwrap_or(Value::Object(Default::default())),
            timeout(a.timeout_ms),
        )
        .await;
        let (ok, body) = render(&outcome);
        Ok(if ok { text(body) } else { error(body) })
    }

    #[tool(
        description = "Save a working script for reuse. It reads its input from `args` and can be run with run_script or called from other scripts as scripts.<name>(args)."
    )]
    async fn save_script(
        &self,
        Parameters(a): Parameters<SaveScriptArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let meta = ScriptMeta {
            name: a.name.clone(),
            description: a.description,
            args: a.args.unwrap_or_default(),
        };
        Ok(match self.host.scripts.save(&meta, &a.code) {
            Ok(()) => text(format!("Saved scripts.{}.", a.name)),
            Err(e) => error(format!("{e:#}")),
        })
    }

    #[tool(description = "List saved scripts with their descriptions and expected args.")]
    async fn list_scripts(
        &self,
        Parameters(_): Parameters<NoArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(text(self.host.scripts.listing()))
    }

    #[tool(description = "Run a saved script by name with the given args.")]
    async fn run_script(
        &self,
        Parameters(a): Parameters<RunScriptArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(code) = self.host.scripts.source(&a.name) else {
            return Ok(error(format!(
                "No saved script named {}. {}",
                a.name,
                self.host.scripts.listing()
            )));
        };
        let catalog = self.host.upstreams.catalog().await;
        let outcome = engine::execute(
            self.host.clone(),
            catalog,
            code,
            a.args.unwrap_or(Value::Object(Default::default())),
            timeout(a.timeout_ms),
        )
        .await;
        let (ok, body) = render(&outcome);
        Ok(if ok { text(body) } else { error(body) })
    }

    #[tool(description = "Delete a saved script.")]
    async fn delete_script(
        &self,
        Parameters(a): Parameters<NameArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(match self.host.scripts.delete(&a.name) {
            Ok(true) => text(format!("Deleted scripts.{}.", a.name)),
            Ok(false) => error(format!("No saved script named {}.", a.name)),
            Err(e) => error(format!("{e:#}")),
        })
    }
}

#[tool_handler]
impl ServerHandler for PtcServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ptc", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Serves MCP on stdin/stdout until the client disconnects.
pub async fn serve(host: Arc<Host>) -> anyhow::Result<()> {
    // Start connecting to upstream servers now, so the first search is quick.
    let upstreams = host.upstreams.clone();
    tokio::spawn(async move {
        upstreams.catalog().await;
    });
    let service = PtcServer::new(host.clone())
        .serve(rmcp::transport::stdio())
        .await?;
    service.waiting().await?;
    host.upstreams.close().await;
    Ok(())
}
