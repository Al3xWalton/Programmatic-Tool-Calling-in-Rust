//! The hub: one MCP server that stands in for all the user's MCP servers.
//!
//! `Hub` connects every configured server as an MCP client and serves their
//! tools as one list, each renamed `<server>.<tool>` with its description
//! and schemas unchanged. A call to `<server>.<tool>` goes to that server
//! under the tool's own name.
//!
//! The prefix uses `.` (not `_`) so the split is exact: `<server>` is the
//! config name sanitized into a JavaScript identifier (`aws-mcp` becomes
//! `aws_mcp`), which may hold `_` but never `.`. Code Mode's
//! `code_mcp_server` then sanitizes each name, so scripts see
//! `codemode.<server>_<tool>(...)`. Messages for people keep the config name.
//!
//! A stdio server's stderr is inherited, so it appears on ptc's own stderr
//! (never stdout, which belongs to the protocol) and a failed start explains
//! itself there.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ErrorData, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig as ServerInfoConfig, Tool,
};
use rmcp::service::{ClientInitializeError, RequestContext, RunningService, ServiceError};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, RoleServer, ServiceExt};

use ptc::connectors::ConnectorTool;
use ptc::connectors::{
    CodemodeConnector, McpConnectionLike, McpConnector, McpConnectorHost, McpTool,
};
use ptc::executor_types::BoxFuture;
use ptc::sanitize_tool_name;
use serde_json::Value;

use crate::config::{ServerConfig, script_name};

/// How long one server may take to start and list its tools.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

type Client = RunningService<RoleClient, ()>;

/// Every connected upstream server, served as one.
pub struct Hub {
    clients: HashMap<String, Client>,
    /// Prefixed tools, in server-name then listing order.
    tools: Vec<Tool>,
}

impl Hub {
    /// Builds a hub from connected clients, listing each one's tools. A
    /// client whose listing fails is reported on stderr and left out.
    ///
    /// Plain `ptc serve` has no approvals, so it fails closed, as Code Mode's
    /// non-durable paths do with `needsApproval` tools: every tool a server's
    /// `requires_approval` names is left out, so scripts can't see or call it.
    /// A server whose `requires_approval` names a tool it doesn't list is left
    /// out whole: a typo must not leave the real tool ungated.
    pub async fn new(
        clients: Vec<(String, Client)>,
        servers: &BTreeMap<String, ServerConfig>,
    ) -> Self {
        let mut hub = Hub {
            clients: HashMap::new(),
            tools: Vec::new(),
        };
        for (name, client) in sorted(clients) {
            if let Some(tools) = list_tools(&name, &client).await {
                let script = script_name(&name);
                let wanted = approval_names(servers, &name);
                let listed: Vec<&str> = tools.iter().map(|t| &*t.name).collect();
                if report_unknown(&name, wanted, &listed) {
                    continue;
                }
                for mut tool in tools {
                    if wanted.contains(&tool.name.to_string()) {
                        continue;
                    }
                    tool.name = format!("{script}.{}", tool.name).into();
                    hub.tools.push(tool);
                }
                hub.clients.insert(script, client);
            }
        }
        hub
    }

    /// Connects every server at once. Each one that fails is reported on
    /// stderr in one line and left out; the rest carry on.
    pub async fn connect(servers: &BTreeMap<String, ServerConfig>) -> Self {
        Self::new(connect_clients(servers).await, servers).await
    }

    /// How many servers are connected.
    pub fn server_count(&self) -> usize {
        self.clients.len()
    }
}

/// Connects every server at once. Each one that fails is reported on stderr
/// in one line and left out; the rest carry on.
async fn connect_clients(servers: &BTreeMap<String, ServerConfig>) -> Vec<(String, Client)> {
    let mut set = tokio::task::JoinSet::new();
    for (name, cfg) in servers {
        let (name, cfg) = (name.clone(), cfg.clone());
        set.spawn(async move {
            let result = tokio::time::timeout(CONNECT_TIMEOUT, open(&cfg))
                .await
                .unwrap_or_else(|_| Err(anyhow!("timed out after {}s", CONNECT_TIMEOUT.as_secs())));
            (name, result)
        });
    }
    let mut clients = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((name, Ok(client))) => clients.push((name, client)),
            Ok((name, Err(e))) => eprintln!("ptc: server \"{name}\" left out: {e:#}"),
            Err(e) => eprintln!("ptc: a server task failed: {e}"),
        }
    }
    clients
}

/// Clients in server-name order, so listings don't depend on connect timing.
fn sorted(mut clients: Vec<(String, Client)>) -> Vec<(String, Client)> {
    clients.sort_by(|a, b| a.0.cmp(&b.0));
    clients
}

/// Lists a server's tools. A failed listing is reported on stderr and the
/// server is left out (`None`).
async fn list_tools(name: &str, client: &Client) -> Option<Vec<Tool>> {
    match client.list_all_tools().await {
        Ok(tools) => Some(tools),
        Err(e) => {
            eprintln!("ptc: server \"{name}\" left out: listing its tools failed: {e}");
            None
        }
    }
}

/// One connected server for the durable runtime: its tools are listed once,
/// at connect time, and calls go to it under each tool's own name.
pub struct UpstreamConnection {
    name: String,
    client: Client,
    instructions: Option<String>,
    tools: Vec<McpTool>,
}

impl UpstreamConnection {
    /// `None` (after a stderr line) when the server's listing fails.
    async fn new(name: String, client: Client) -> Option<Self> {
        let tools = list_tools(&name, &client).await?;
        let instructions = client
            .peer_info()
            .and_then(|info| info.instructions.clone());
        Some(UpstreamConnection {
            name,
            client,
            instructions,
            tools: tools.into_iter().map(mcp_tool).collect(),
        })
    }
}

fn mcp_tool(tool: Tool) -> McpTool {
    McpTool {
        name: tool.name.to_string(),
        description: tool.description.map(|d| d.to_string()),
        input_schema: Value::Object((*tool.input_schema).clone()),
        output_schema: tool.output_schema.map(|s| Value::Object((*s).clone())),
    }
}

impl McpConnectionLike for UpstreamConnection {
    fn name(&self) -> Option<String> {
        Some(self.name.clone())
    }

    fn instructions(&self) -> Option<String> {
        self.instructions.clone()
    }

    fn tools(&self) -> Option<Vec<McpTool>> {
        Some(self.tools.clone())
    }

    fn call_tool(
        &self,
        name: &str,
        arguments: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let name = name.to_string();
        Box::pin(async move {
            let mut params = CallToolRequestParams::new(name);
            match arguments {
                None | Some(Value::Null) => {}
                Some(Value::Object(map)) => params = params.with_arguments(map),
                Some(_) => return Err("a tool's arguments must be an object".to_string()),
            }
            match self.client.call_tool(params).await {
                Ok(result) => serde_json::to_value(&result).map_err(|e| e.to_string()),
                Err(ServiceError::McpError(e)) => Err(e.message.to_string()),
                Err(e) => Err(format!("server \"{}\" failed: {e}", self.name)),
            }
        })
    }
}

/// The connector for one configured server, named as scripts see it: its
/// config name sanitized into an identifier.
struct UpstreamConnector {
    name: String,
    connection: Arc<UpstreamConnection>,
    /// Tool names that pause for approval, already sanitized: the `tool`
    /// hook is given the sanitized name.
    requires_approval: HashSet<String>,
}

impl McpConnector for UpstreamConnector {
    fn name(&self) -> String {
        self.name.clone()
    }

    /// Sets `requires_approval` on the tools the config lists.
    fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
        ConnectorTool {
            requires_approval: t.requires_approval || self.requires_approval.contains(name),
            ..t
        }
    }

    fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
        Box::pin(async move {
            let connection: Arc<dyn McpConnectionLike> = self.connection.clone();
            Ok(connection)
        })
    }
}

/// Connects every server and returns one connector per server that is up,
/// in name order. A server whose listing fails, or whose name is Code Mode's
/// reserved `codemode`, is left out with one stderr line.
pub async fn connect_connectors(
    servers: &BTreeMap<String, ServerConfig>,
) -> Vec<Arc<dyn CodemodeConnector>> {
    let mut connectors: Vec<Arc<dyn CodemodeConnector>> = Vec::new();
    for (name, client) in sorted(connect_clients(servers).await) {
        if script_name(&name) == RESERVED_NAME {
            eprintln!(
                "ptc: server \"{name}\" left out: \"{RESERVED_NAME}\" is reserved by Code Mode in --durable mode; rename it in the config"
            );
            continue;
        }
        if let Some(connection) = UpstreamConnection::new(name.clone(), client).await {
            let listed: Vec<&str> = connection.tools.iter().map(|t| t.name.as_str()).collect();
            let wanted = approval_names(servers, &name);
            if report_unknown(&name, wanted, &listed) {
                continue;
            }
            connectors.push(Arc::new(McpConnectorHost::new(UpstreamConnector {
                requires_approval: wanted.iter().map(|t| sanitize_tool_name(t)).collect(),
                name: script_name(&name),
                connection: Arc::new(connection),
            })));
        }
    }
    connectors
}

/// The `requires_approval` names configured for `server`.
fn approval_names<'a>(servers: &'a BTreeMap<String, ServerConfig>, server: &str) -> &'a [String] {
    servers
        .get(server)
        .map(|cfg| cfg.requires_approval.as_slice())
        .unwrap_or_default()
}

/// Reports, in one stderr line, the `requires_approval` names the server
/// doesn't list, and says whether there were any: the server is then left out.
fn report_unknown(server: &str, wanted: &[String], listed: &[&str]) -> bool {
    let unknown = unknown_tools(wanted, listed);
    if unknown.is_empty() {
        return false;
    }
    eprintln!(
        "ptc: server \"{server}\" left out: requires_approval names {}, which the server doesn't list; check the spelling",
        unknown
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    true
}

/// The `requires_approval` entries the server doesn't list: likely typos.
fn unknown_tools<'a>(wanted: &'a [String], listed: &[&str]) -> Vec<&'a str> {
    wanted
        .iter()
        .map(String::as_str)
        .filter(|w| !listed.contains(w))
        .collect()
}

/// The one connector name Code Mode's runtime refuses.
const RESERVED_NAME: &str = "codemode";

/// Starts or reaches one server and completes the MCP handshake.
async fn open(cfg: &ServerConfig) -> Result<Client> {
    if let Some(url) = &cfg.url {
        let mut headers = HashMap::new();
        for (k, v) in &cfg.headers {
            let name = http::HeaderName::try_from(k.as_str())
                .map_err(|_| anyhow!("header name \"{k}\" is not valid"))?;
            let value = http::HeaderValue::try_from(v.as_str())
                .map_err(|_| anyhow!("the value of header \"{k}\" is not valid"))?;
            headers.insert(name, value);
        }
        let config =
            StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(headers);
        ().serve(StreamableHttpClientTransport::from_config(config))
            .await
            .map_err(init_error)
    } else if let Some(command) = &cfg.command {
        let cmd = tokio::process::Command::new(command).configure(|c| {
            c.args(&cfg.args).envs(&cfg.env);
            if let Some(dir) = &cfg.cwd {
                c.current_dir(dir);
            }
        });
        let (transport, _) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("starting {command}"))?;
        ().serve(transport).await.map_err(init_error)
    } else {
        bail!("needs either `command` or `url`")
    }
}

/// Turns a failed handshake into a reason a model can act on, without
/// rmcp's Rust type paths.
fn init_error(e: ClientInitializeError) -> anyhow::Error {
    if e.is_authorization_required() {
        return anyhow!(
            "needs a sign-in (OAuth), which ptc doesn't support yet; add a token in ptc's config headers if the server accepts one"
        );
    }
    match e {
        ClientInitializeError::TransportError { error, context } => {
            anyhow!("{}, when {context}", error.error)
        }
        other => anyhow!(other),
    }
}

impl ServerHandler for Hub {
    fn get_info(&self) -> ServerInfoConfig {
        ServerInfoConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ptc", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let unknown = || {
            ErrorData::invalid_params(
                format!(
                    "{} is not a tool; names look like <server>.<tool>, and the server must be connected",
                    request.name
                ),
                None,
            )
        };
        let (server, tool) = request.name.split_once('.').ok_or_else(unknown)?;
        let client = self.clients.get(server).ok_or_else(unknown)?;
        let known = self.tools.iter().any(|t| t.name == request.name);
        if !known {
            return Err(unknown());
        }
        let mut upstream = CallToolRequestParams::new(tool.to_string());
        if let Some(arguments) = request.arguments.clone() {
            upstream = upstream.with_arguments(arguments);
        }
        match client.call_tool(upstream).await {
            Ok(result) => Ok(result.into()),
            Err(ServiceError::McpError(e)) => Err(e),
            Err(e) => Err(ErrorData::internal_error(
                format!("server \"{server}\" failed: {e}"),
                None,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ptc::executor::{QuickJsExecutor, QuickJsExecutorOptions};
    use ptc::mcp::{CodeMcpServerOptions, code_mcp_server};
    use rmcp::model::{CallToolResult, ContentBlock};
    use serde_json::{Map, Value, json};
    use std::sync::Arc;

    /// A test upstream with `echo` and `add`, each tagged with its own name.
    struct Upstream(&'static str);

    impl ServerHandler for Upstream {
        fn get_info(&self) -> ServerInfoConfig {
            ServerInfoConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let schema: Map<String, Value> = match json!({"type": "object", "properties": {"x": {"type": "number"}}})
            {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            Ok(ListToolsResult::with_all_items(vec![
                Tool::new("echo", "Echoes x with the server name", schema.clone()),
                Tool::new("fail", "Always errors", schema),
            ]))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            match &*request.name {
                "echo" => {
                    let x = request
                        .arguments
                        .as_ref()
                        .and_then(|a| a.get("x"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let text = json!({"from": self.0, "x": x}).to_string();
                    Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
                }
                "fail" => Ok(CallToolResult::error(vec![ContentBlock::text("boom")]).into()),
                other => Err(ErrorData::invalid_params(format!("no tool {other}"), None)),
            }
        }
    }

    type Running = RunningService<RoleServer, Upstream>;

    /// Connects an in-process upstream; the server half must stay alive.
    async fn upstream(name: &'static str) -> (Running, Client) {
        let (a, b) = tokio::io::duplex(1 << 20);
        tokio::try_join!(
            async { Upstream(name).serve(a).await.map_err(|e| e.to_string()) },
            async { ().serve(b).await.map_err(|e| e.to_string()) },
        )
        .unwrap()
    }

    /// Serves a handler and returns a client for it, both ends alive.
    async fn client_of<H: ServerHandler>(handler: H) -> (RunningService<RoleServer, H>, Client) {
        let (a, b) = tokio::io::duplex(1 << 20);
        tokio::try_join!(
            async { handler.serve(a).await.map_err(|e| e.to_string()) },
            async { ().serve(b).await.map_err(|e| e.to_string()) },
        )
        .unwrap()
    }

    async fn two_server_hub() -> (Hub, Running, Running) {
        let (sa, ca) = upstream("alpha").await;
        let (sb, cb) = upstream("beta").await;
        let hub = Hub::new(
            vec![("beta".into(), cb), ("alpha".into(), ca)],
            &BTreeMap::new(),
        )
        .await;
        (hub, sa, sb)
    }

    #[test]
    fn unknown_approval_names_are_the_ones_the_server_lacks() {
        let wanted = vec!["greet".to_string(), "gret".to_string()];
        assert_eq!(unknown_tools(&wanted, &["add", "greet"]), ["gret"]);
        assert!(unknown_tools(&[], &["add"]).is_empty());
    }

    fn approving(entries: &[&str]) -> ServerConfig {
        ServerConfig {
            requires_approval: entries.iter().map(|e| e.to_string()).collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn plain_serve_leaves_out_tools_that_require_approval() {
        let (sa, ca) = upstream("alpha").await;
        let servers = BTreeMap::from([("alpha".to_string(), approving(&["fail"]))]);
        let hub = Hub::new(vec![("alpha".into(), ca)], &servers).await;
        let (_server, client) = client_of(hub).await;
        let names: Vec<_> = client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["alpha.echo"]);
        let err = client
            .call_tool(CallToolRequestParams::new("alpha.fail"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::McpError(_)));
        drop(sa);
    }

    #[tokio::test]
    async fn a_misspelt_approval_name_leaves_the_server_out() {
        let (sa, ca) = upstream("alpha").await;
        let (sb, cb) = upstream("beta").await;
        let servers = BTreeMap::from([("alpha".to_string(), approving(&["fial"]))]);
        let hub = Hub::new(vec![("alpha".into(), ca), ("beta".into(), cb)], &servers).await;
        assert_eq!(hub.server_count(), 1);
        let (_server, client) = client_of(hub).await;
        let names: Vec<_> = client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["beta.echo", "beta.fail"]);
        drop((sa, sb));
    }

    #[tokio::test]
    async fn lists_every_tool_prefixed_with_its_server() {
        let (hub, _sa, _sb) = two_server_hub().await;
        let (_server, client) = client_of(hub).await;
        let tools = client.list_all_tools().await.unwrap();
        let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(
            names,
            ["alpha.echo", "alpha.fail", "beta.echo", "beta.fail"]
        );
        assert_eq!(
            tools[0].description.as_deref(),
            Some("Echoes x with the server name")
        );
        assert_eq!(tools[0].input_schema["properties"]["x"]["type"], "number");
    }

    #[tokio::test]
    async fn calls_go_to_the_right_server_under_the_original_name() {
        let (hub, _sa, _sb) = two_server_hub().await;
        let (_server, client) = client_of(hub).await;
        for server in ["alpha", "beta"] {
            let args = json!({"x": 7}).as_object().cloned().unwrap();
            let result = client
                .call_tool(
                    CallToolRequestParams::new(format!("{server}.echo")).with_arguments(args),
                )
                .await
                .unwrap();
            let text = serde_json::to_value(&result).unwrap()["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                json!({"from": server, "x": 7})
            );
        }
    }

    #[tokio::test]
    async fn an_upstream_error_result_is_returned_unchanged() {
        let (hub, _sa, _sb) = two_server_hub().await;
        let (_server, client) = client_of(hub).await;
        let result = client
            .call_tool(CallToolRequestParams::new("alpha.fail"))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn unknown_servers_and_tools_are_invalid_params() {
        let (hub, _sa, _sb) = two_server_hub().await;
        let (_server, client) = client_of(hub).await;
        for name in ["gamma.echo", "alpha.nope", "echo", ""] {
            let err = client
                .call_tool(CallToolRequestParams::new(name.to_string()))
                .await
                .unwrap_err();
            match err {
                ServiceError::McpError(e) => {
                    assert_eq!(e.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{name}");
                }
                other => panic!("{name}: {other}"),
            }
        }
    }

    #[tokio::test]
    async fn a_script_calls_tools_from_both_servers_in_one_run() {
        let (hub, _sa, _sb) = two_server_hub().await;
        let server = code_mcp_server(CodeMcpServerOptions {
            server: hub,
            executor: Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default())),
            description: None,
        })
        .await
        .unwrap();
        let (_running, client) = client_of(server).await;
        let code = "async () => { const a = await codemode.alpha_echo({ x: 1 }); const b = await codemode.beta_echo({ x: 2 }); return [a, b]; }";
        let args = json!({"code": code}).as_object().cloned().unwrap();
        let result = client
            .call_tool(CallToolRequestParams::new("code").with_arguments(args))
            .await
            .unwrap();
        let value = serde_json::to_value(&result).unwrap();
        let text = value["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            parsed,
            json!([{"from": "alpha", "x": 1}, {"from": "beta", "x": 2}])
        );
    }
}
