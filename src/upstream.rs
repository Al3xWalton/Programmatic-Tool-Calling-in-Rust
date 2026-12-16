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
//! A stdio server's stderr is piped: every line is forwarded to ptc's own
//! stderr (never stdout, which belongs to the protocol), and the last few are
//! kept so that a server left out says why in ptc's own line.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ErrorData, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig as ServerInfoConfig, Tool,
};
use rmcp::service::{ClientInitializeError, RequestContext, RunningService, ServiceError};
use rmcp::transport::auth::{AuthClient, AuthError, AuthorizationManager, OAuthClientConfig};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, RoleServer, ServiceExt};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::watch;

use ptc::connectors::ConnectorTool;
use ptc::connectors::{
    CodemodeConnector, McpConnectionLike, McpConnector, McpConnectorHost, McpTool,
};
use ptc::executor_types::BoxFuture;
use ptc::sanitize_tool_name;
use serde_json::Value;

use crate::auth::{Store, is_loopback, plain};
use crate::config::{ServerConfig, script_name};

/// How long one server may take to start and list its tools.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

/// Stderr lines kept per stdio server, for explaining why it was left out.
const STDERR_KEPT: usize = 5;
/// Stderr lines shown in a left-out reason.
const STDERR_SHOWN: usize = 3;
/// Characters kept of each stderr line shown.
const STDERR_LINE_CHARS: usize = 200;
/// Longest stderr line forwarded, in characters; the rest is cut.
const FORWARD_LINE_CHARS: usize = 4_000;
/// Bytes read of one stderr line before the rest is skipped unread into
/// memory: room for 4,000 characters of any width.
const FORWARD_LINE_BYTES: usize = 4 * FORWARD_LINE_CHARS;
/// How long to wait for a dead server's last stderr lines to arrive.
const STDERR_SETTLE: Duration = Duration::from_millis(500);

type Client = RunningService<RoleClient, ()>;

/// The last lines a stdio server wrote to stderr, kept while it runs.
#[derive(Clone)]
struct StderrTail {
    lines: Arc<Mutex<VecDeque<String>>>,
    /// Turns true when the stream ends.
    closed: watch::Receiver<bool>,
    closed_tx: Arc<watch::Sender<bool>>,
}

impl StderrTail {
    fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            lines: Arc::default(),
            closed: rx,
            closed_tx: Arc::new(tx),
        }
    }

    /// Keeps `line`, dropping the oldest when full.
    fn push(&self, line: String) {
        if let Ok(mut lines) = self.lines.lock() {
            if lines.len() == STDERR_KEPT {
                lines.pop_front();
            }
            lines.push_back(line);
        }
    }

    /// Reads `stderr` for the child's whole life, so it never blocks on a
    /// full pipe. Every line is forwarded to ptc's stderr as it arrives.
    fn spawn_reader(&self, stderr: tokio::process::ChildStderr) {
        let tail = self.clone();
        tokio::spawn(async move {
            // Raw bytes per line, so output that isn't UTF-8 never ends the
            // loop: the pipe stays drained until EOF or a real I/O error.
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            while let Ok(Some(cut)) = read_capped_line(&mut reader, &mut buf).await {
                let line = forwarded_line(&buf, cut);
                eprintln!("{line}");
                tail.push(line);
            }
            let _ = tail.closed_tx.send(true);
        });
    }

    /// The reason's stderr suffix: the last few lines, redacted and cut
    /// short, or empty. Waits briefly for lines still in flight when the
    /// server has just died.
    async fn explain(&self) -> String {
        let mut closed = self.closed.clone();
        let _ = tokio::time::timeout(STDERR_SETTLE, closed.wait_for(|c| *c)).await;
        let lines: Vec<String> = self
            .lines
            .lock()
            .map(|l| l.iter().cloned().collect())
            .unwrap_or_default();
        stderr_reason(&lines)
    }
}

/// Reads one line into `buf` (cleared first), keeping at most
/// `FORWARD_LINE_BYTES` of it and discarding the rest as it arrives, so an
/// endless line can't grow memory. `Ok(None)` at the end of the stream;
/// `Ok(Some(cut))` otherwise, `cut` being whether bytes were dropped.
async fn read_capped_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let (mut cut, mut seen) = (false, false);
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(seen.then_some(cut));
        }
        seen = true;
        let (used, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let room = FORWARD_LINE_BYTES.saturating_sub(buf.len());
        let keep = used.min(room);
        buf.extend_from_slice(&chunk[..keep]);
        cut |= keep < used && !(done && keep + 1 == used);
        reader.consume(used);
        if done {
            return Ok(Some(cut));
        }
    }
}

/// One stderr line as ptc forwards it: lossy UTF-8, control characters and
/// URL paths removed (see [`plain`]), at most `FORWARD_LINE_CHARS`
/// characters, with a marker when anything was cut.
fn forwarded_line(raw: &[u8], cut: bool) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = plain(&text.trim_end_matches(['\n', '\r']));
    if cut || text.chars().count() > FORWARD_LINE_CHARS {
        let kept: String = text.chars().take(FORWARD_LINE_CHARS).collect();
        format!("{kept} [line cut]")
    } else {
        text
    }
}

/// `"; its stderr said: a | b"` for the last non-empty `lines`, each redacted
/// and cut short; empty when there are none.
fn stderr_reason(lines: &[String]) -> String {
    let nonblank: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let first = nonblank.len().saturating_sub(STDERR_SHOWN);
    let shown: Vec<String> = nonblank[first..]
        .iter()
        .map(|l| redact(l.trim()).chars().take(STDERR_LINE_CHARS).collect())
        .collect();
    if shown.is_empty() {
        String::new()
    } else {
        format!("; its stderr said: {}", shown.join(" | "))
    }
}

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
    #[cfg(test)]
    pub async fn new(
        clients: Vec<(String, Client)>,
        servers: &BTreeMap<String, ServerConfig>,
    ) -> Self {
        Self::with_tails(clients, &HashMap::new(), servers).await
    }

    /// [`Hub::new`], with each stdio server's stderr tail for explaining a
    /// failed listing.
    async fn with_tails(
        clients: Vec<(String, Client)>,
        tails: &HashMap<String, StderrTail>,
        servers: &BTreeMap<String, ServerConfig>,
    ) -> Self {
        let mut hub = Hub {
            clients: HashMap::new(),
            tools: Vec::new(),
        };
        for (name, client) in sorted(clients) {
            if let Some(tools) = list_tools(&name, &client, tails.get(&name)).await {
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
        let (clients, tails) = connect_clients(servers).await;
        Self::with_tails(clients, &tails, servers).await
    }

    /// How many servers are connected.
    pub fn server_count(&self) -> usize {
        self.clients.len()
    }
}

/// Connects every server at once. Each one that fails is reported on stderr
/// in one line and left out; the rest carry on.
async fn connect_clients(
    servers: &BTreeMap<String, ServerConfig>,
) -> (Vec<(String, Client)>, HashMap<String, StderrTail>) {
    let mut set = tokio::task::JoinSet::new();
    for (name, cfg) in servers {
        let (name, cfg) = (name.clone(), cfg.clone());
        set.spawn(async move {
            let tail = StderrTail::new();
            let result = tokio::time::timeout(CONNECT_TIMEOUT, open(&name, &cfg, &tail))
                .await
                .unwrap_or_else(|_| Err(anyhow!("timed out after {}s", CONNECT_TIMEOUT.as_secs())));
            let result = match result {
                Ok(client) => Ok(client),
                Err(e) if cfg.url.is_none() && cfg.command.is_some() => {
                    Err(anyhow!("{e:#}{}", tail.explain().await))
                }
                Err(e) => Err(e),
            };
            (name, result, tail)
        });
    }
    let mut clients = Vec::new();
    let mut tails = HashMap::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((name, Ok(client), tail)) => {
                tails.insert(name.clone(), tail);
                clients.push((name, client));
            }
            Ok((name, Err(e), _)) => eprintln!("ptc: server \"{name}\" left out: {e:#}"),
            Err(e) => eprintln!("ptc: a server task failed: {e}"),
        }
    }
    (clients, tails)
}

/// Clients in server-name order, so listings don't depend on connect timing.
fn sorted(mut clients: Vec<(String, Client)>) -> Vec<(String, Client)> {
    clients.sort_by(|a, b| a.0.cmp(&b.0));
    clients
}

/// Lists a server's tools. A failed listing is reported on stderr, with the
/// server's own last stderr lines if it has any, and the server is left out
/// (`None`).
async fn list_tools(name: &str, client: &Client, tail: Option<&StderrTail>) -> Option<Vec<Tool>> {
    match client.list_all_tools().await {
        Ok(tools) => Some(tools),
        Err(e) => {
            let why = match tail {
                Some(tail) => tail.explain().await,
                None => String::new(),
            };
            eprintln!(
                "ptc: server \"{name}\" left out: listing its tools failed: {}{why}",
                plain(&e)
            );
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
    async fn new(name: String, client: Client, tail: Option<&StderrTail>) -> Option<Self> {
        let tools = list_tools(&name, &client, tail).await?;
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
                Err(e) => Err(format!("server \"{}\" failed: {}", self.name, plain(&e))),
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
    let (clients, tails) = connect_clients(servers).await;
    for (name, client) in sorted(clients) {
        if script_name(&name) == RESERVED_NAME {
            eprintln!(
                "ptc: server \"{name}\" left out: \"{RESERVED_NAME}\" is reserved by Code Mode in --durable mode; rename it in the config"
            );
            continue;
        }
        if let Some(connection) =
            UpstreamConnection::new(name.clone(), client, tails.get(&name)).await
        {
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

/// Starts or reaches one server and completes the MCP handshake. `name` is the
/// server's key in the config, which also names its stored sign-in.
async fn open(name: &str, cfg: &ServerConfig, tail: &StderrTail) -> Result<Client> {
    if let Some(url) = &cfg.url {
        if url.trim_start().to_ascii_lowercase().starts_with("http://") && !is_loopback(url) {
            eprintln!(
                "ptc: server \"{name}\" uses {}, which is not encrypted: its headers and tokens travel in cleartext; use https:// if the server offers it",
                plain(url)
            );
        }
        let mut headers = HashMap::new();
        for (k, v) in &cfg.headers {
            let name = http::HeaderName::try_from(k.as_str())
                .map_err(|_| anyhow!("header name \"{k}\" is not valid"))?;
            let value = http::HeaderValue::try_from(v.as_str())
                .map_err(|_| anyhow!("the value of header \"{k}\" is not valid"))?;
            headers.insert(name, value);
        }
        // A stored sign-in (`ptc auth login`) makes the server a signed-in one.
        let stored = match &cfg.auth_dir {
            Some(dir) => {
                let store = Store::new(dir.clone(), name, url);
                store.read()?.map(|saved| (store, saved))
            }
            None => None,
        };
        let Some((store, saved)) = stored else {
            let config =
                StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(headers);
            return ().serve(StreamableHttpClientTransport::from_config(config))
                .await
                .map_err(|e| init_error(e, name, false));
        };
        let mut manager = AuthorizationManager::new(url.as_str())
            .await
            .map_err(|e| anyhow!("setting up the sign-in failed: {}", plain(&e)))?;
        manager.set_credential_store(store);
        // Discovery runs here: refreshing needs the token endpoint.
        match manager.initialize_from_store().await {
            Ok(true) => {}
            // No token left, or the server's issuer changed and the old
            // sign-in was cleared.
            Ok(false) | Err(AuthError::AuthorizationRequired) => bail!(expired(name)),
            Err(e) => bail!("setting up the sign-in failed: {}", plain(&e)),
        }
        // rmcp configures the client without the secret DCR returned.
        if let Some(secret) = saved.client_secret {
            let client = OAuthClientConfig::new(saved.credentials.client_id.clone(), url.as_str())
                .with_client_secret(secret);
            manager
                .configure_client(client)
                .map_err(|e| anyhow!("setting up the sign-in failed: {}", plain(&e)))?;
        }
        // The token takes the place of a configured `Authorization` header:
        // rmcp would otherwise send both. Other headers are still sent.
        headers.remove(&http::header::AUTHORIZATION);
        let config =
            StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(headers);
        let client = AuthClient::new(signed_in_client()?, manager);
        ().serve(StreamableHttpClientTransport::with_client(client, config))
            .await
            .map_err(|e| init_error(e, name, true))
    } else if let Some(command) = &cfg.command {
        let cmd = tokio::process::Command::new(command).configure(|c| {
            c.args(&cfg.args).envs(&cfg.env);
            if let Some(dir) = &cfg.cwd {
                c.current_dir(dir);
            }
        });
        let (transport, stderr) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {command}"))?;
        if let Some(stderr) = stderr {
            tail.spawn_reader(stderr);
        }
        ().serve(transport).await.map_err(|e| {
            if e.is_authorization_required() {
                anyhow!("the server asks for a sign-in, which only `url` servers support")
            } else {
                init_error(e, name, false)
            }
        })
    } else {
        bail!("needs either `command` or `url`")
    }
}

/// Why a signed-in server's sign-in no longer works.
fn expired(name: &str) -> String {
    format!("its sign-in has expired or was revoked: run `ptc auth login {name}`")
}

/// The HTTP client for a signed-in server, which carries its token.
fn signed_in_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if follows(attempt.status(), attempt.previous(), attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .context("building the HTTP client")
}

/// Redirects a signed-in server's requests may follow: 307 and 308, to the
/// same origin, at most 10 hops. Those keep the method and body, and the
/// token and the config's headers never go to another host. Anything else is
/// handed back as the response.
fn follows(status: reqwest::StatusCode, previous: &[reqwest::Url], next: &reqwest::Url) -> bool {
    matches!(status.as_u16(), 307 | 308)
        && previous.len() < 10
        && previous
            .first()
            .is_some_and(|first| first.origin() == next.origin())
}

/// Turns a failed handshake into a reason a model can act on, without
/// rmcp's Rust type paths. `signed_in` is whether a sign-in was stored.
fn init_error(e: ClientInitializeError, name: &str, signed_in: bool) -> anyhow::Error {
    if e.is_authorization_required() {
        return if signed_in {
            anyhow!(expired(name))
        } else {
            anyhow!(
                "needs a sign-in: run `ptc auth login {name}`; or add a token in ptc's config headers if the server accepts one"
            )
        };
    }
    match e {
        ClientInitializeError::TransportError { error, context } => {
            anyhow!("{}, when {context}", plain(&error.error))
        }
        other => anyhow!(plain(&other)),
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
                format!("server \"{server}\" failed: {}", plain(&e)),
                None,
            )),
        }
    }
}

/// Best-effort masking of the secret shapes it recognises in text from a
/// server: bearer tokens, values after `token=`, `key=`, `secret=` and
/// `password=`, `sk-` and `ghp_` tokens, and any run of 24 or more letters
/// and digits mixing both. It is a heuristic, not a guarantee: a secret in any
/// other shape (a short password, a word) passes through unchanged. Ordinary
/// words, paths and URLs stay readable.
fn redact(text: &str) -> String {
    const HIDDEN: &str = "[redacted]";
    let is_value_end = |c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';');

    // Pass 1: `Bearer <x>` and `name=<value>`; both hide the text after a marker.
    let mut out = String::new();
    let mut rest = text;
    'scan: while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let hit = ["bearer ", "token=", "key=", "secret=", "password="]
            .iter()
            .filter_map(|m| lower.find(m).map(|at| (at, m.len())))
            .min();
        let Some((at, len)) = hit else {
            out.push_str(rest);
            break 'scan;
        };
        let after = &rest[at + len..];
        let skip = after.find(is_value_end).unwrap_or(after.len());
        out.push_str(&rest[..at + len]);
        if skip > 0 {
            out.push_str(HIDDEN);
        }
        rest = &after[skip..];
    }

    // Pass 2: `sk-` / `ghp_` tokens and long mixed letter-digit runs.
    let long_mixed = |run: &str| {
        run.len() >= 24
            && run.chars().any(|c| c.is_ascii_digit())
            && run.chars().any(|c| c.is_ascii_alphabetic())
    };
    let mut result = String::new();
    let mut word = String::new();
    // A trailing space flushes the last word.
    for c in out.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            word.push(c);
            continue;
        }
        let prefixed = ["sk-", "ghp_"]
            .iter()
            .any(|p| word.starts_with(p) && word.len() >= p.len() + 10);
        if prefixed {
            result.push_str(HIDDEN);
        } else {
            let mut run = String::new();
            for w in word.chars().chain(std::iter::once('-')) {
                if w.is_ascii_alphanumeric() {
                    run.push(w);
                    continue;
                }
                result.push_str(if long_mixed(&run) { HIDDEN } else { &run });
                run.clear();
                result.push(w);
            }
            // Drop the `-` that flushed the last run.
            result.pop();
        }
        word.clear();
        result.push(c);
    }
    // Drop the flushing space.
    result.pop();
    result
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

    #[test]
    fn stderr_reason_keeps_the_last_nonblank_lines() {
        let lines: Vec<String> = ["one", "", "two", "three", "  ", "four", "five"]
            .iter()
            .map(|l| l.to_string())
            .collect();
        assert_eq!(
            stderr_reason(&lines),
            "; its stderr said: three | four | five"
        );
        assert_eq!(stderr_reason(&[]), "");
        assert_eq!(stderr_reason(&["  ".to_string()]), "");
    }

    #[test]
    fn stderr_reason_cuts_long_lines_and_redacts() {
        let long = "x".repeat(STDERR_LINE_CHARS + 50);
        let reason = stderr_reason(&[long, "Authorization: Bearer abc.def".to_string()]);
        let (first, second) = reason
            .trim_start_matches("; its stderr said: ")
            .split_once(" | ")
            .expect("two lines");
        assert_eq!(first.chars().count(), STDERR_LINE_CHARS);
        assert_eq!(second, "Authorization: Bearer [redacted]");
    }

    #[test]
    fn tail_keeps_only_the_newest_lines() {
        let tail = StderrTail::new();
        for i in 0..STDERR_KEPT + 3 {
            tail.push(format!("line {i}"));
        }
        let lines = tail.lines.lock().expect("lock");
        assert_eq!(lines.len(), STDERR_KEPT);
        assert_eq!(lines.front().map(String::as_str), Some("line 3"));
    }

    /// A stdio server that writes to stderr and exits is left out with its
    /// own words in the reason.
    #[tokio::test]
    async fn left_out_reason_carries_the_servers_stderr() {
        let mut servers = BTreeMap::new();
        servers.insert(
            "t".to_string(),
            ServerConfig {
                command: Some("sh".to_string()),
                args: vec![
                    "-c".to_string(),
                    "echo 'sign-in expired' >&2; exit 1".to_string(),
                ],
                ..Default::default()
            },
        );
        let tail = StderrTail::new();
        let err = open("t", &servers["t"], &tail)
            .await
            .map(|_| ())
            .expect_err("sh is not an MCP server");
        let reason = format!("{err:#}{}", tail.explain().await);
        assert!(
            reason.contains("; its stderr said: sign-in expired"),
            "{reason}"
        );
    }

    /// Stderr that isn't UTF-8 must not stop the reader: a later normal line
    /// still reaches the reason.
    #[tokio::test]
    async fn non_utf8_stderr_does_not_stop_the_reader() {
        let cfg = ServerConfig {
            command: Some("sh".to_string()),
            args: vec![
                "-c".to_string(),
                "printf '\\377\\376 bad\\n' >&2; sleep 0.2; echo 'sign-in expired' >&2; exit 1"
                    .to_string(),
            ],
            ..Default::default()
        };
        let tail = StderrTail::new();
        let err = open("t", &cfg, &tail)
            .await
            .map(|_| ())
            .expect_err("sh is not an MCP server");
        let reason = format!("{err:#}{}", tail.explain().await);
        assert!(reason.contains("sign-in expired"), "{reason}");
    }

    #[tokio::test]
    async fn an_endless_line_is_read_in_bounded_memory_and_cut() {
        let mut data = vec![b'a'; FORWARD_LINE_BYTES * 3 + 7];
        data.extend_from_slice(b"\nnext\nexact\n");
        let mut reader = tokio::io::BufReader::with_capacity(64, &data[..]);
        let mut buf = Vec::new();
        let cut = read_capped_line(&mut reader, &mut buf).await.unwrap();
        assert_eq!(cut, Some(true));
        assert_eq!(buf.len(), FORWARD_LINE_BYTES);
        let line = forwarded_line(&buf, true);
        assert!(line.ends_with(" [line cut]"));
        assert_eq!(
            line.chars().count(),
            FORWARD_LINE_CHARS + " [line cut]".len()
        );
        // The next lines are read normally.
        assert_eq!(
            read_capped_line(&mut reader, &mut buf).await.unwrap(),
            Some(false)
        );
        assert_eq!(forwarded_line(&buf, false), "next");
        assert_eq!(
            read_capped_line(&mut reader, &mut buf).await.unwrap(),
            Some(false)
        );
        assert_eq!(read_capped_line(&mut reader, &mut buf).await.unwrap(), None);
    }

    #[test]
    fn a_forwarded_line_loses_escapes_and_url_paths() {
        let line = forwarded_line(
            b"\x1b[31mfail\x1b[0m at http://h:1/p?key=SECRETQ\r\n",
            false,
        );
        assert_eq!(line, "[31mfail[0m at http://h:1");
        let long = "x".repeat(FORWARD_LINE_CHARS + 1);
        assert!(forwarded_line(long.as_bytes(), false).ends_with(" [line cut]"));
        assert_eq!(forwarded_line(&[0xff, b'a'], false), "\u{fffd}a");
    }

    #[test]
    fn a_signed_in_server_follows_only_same_origin_307_and_308() {
        use reqwest::{StatusCode, Url};
        let url = |u: &str| Url::parse(u).unwrap();
        let first = url("http://127.0.0.1:1/mcp");
        let same = url("http://127.0.0.1:1/other");
        let other_port = url("http://127.0.0.1:2/mcp");
        let other_host = url("http://example.com:1/mcp");
        let from = std::slice::from_ref(&first);
        assert!(follows(StatusCode::TEMPORARY_REDIRECT, from, &same));
        assert!(follows(StatusCode::PERMANENT_REDIRECT, from, &same));
        assert!(!follows(StatusCode::FOUND, from, &same));
        assert!(!follows(StatusCode::SEE_OTHER, from, &same));
        assert!(!follows(StatusCode::MOVED_PERMANENTLY, from, &same));
        assert!(!follows(StatusCode::TEMPORARY_REDIRECT, from, &other_port));
        assert!(!follows(StatusCode::TEMPORARY_REDIRECT, from, &other_host));
        let ten = vec![first.clone(); 10];
        assert!(!follows(StatusCode::TEMPORARY_REDIRECT, &ten, &same));
        assert!(follows(StatusCode::TEMPORARY_REDIRECT, &ten[..9], &same));
    }
}
