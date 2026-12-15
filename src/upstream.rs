//! Connections to the user's MCP servers, as an MCP client.
//!
//! Every enabled server is connected once, in parallel, when the catalog is
//! first needed; its tools are listed then. A server that fails to connect is
//! reported in search results instead of failing the whole catalog.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::model::CallToolRequestParams;
use rmcp::service::{ClientInitializeError, RunningService};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{OnceCell, watch};

use crate::catalog::Catalog;
use crate::config::{Config, ServerConfig};

/// How long one server may take to start and list its tools.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

/// Stderr lines kept per stdio server, for explaining a failed start.
const STDERR_KEPT: usize = 5;
/// Stderr lines shown in an unavailable reason.
const STDERR_SHOWN: usize = 3;
/// Characters kept of each stderr line shown.
const STDERR_LINE_CHARS: usize = 200;
/// How long to wait for a dead server's last stderr lines to arrive.
const STDERR_SETTLE: Duration = Duration::from_millis(500);

type Client = RunningService<RoleClient, ()>;

/// All configured servers, connected on first use.
pub struct Upstreams {
    servers: BTreeMap<String, ServerConfig>,
    /// Names of servers switched off in the config; listed, never connected.
    disabled: Vec<String>,
    state: OnceCell<Connected>,
}

struct Connected {
    clients: HashMap<String, Arc<Client>>,
    catalog: Arc<Catalog>,
}

impl Upstreams {
    /// Prepares connections for the config's enabled servers; nothing starts yet.
    pub fn new(config: &Config) -> Self {
        let servers = config
            .servers
            .iter()
            .filter(|(_, s)| !s.disabled)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let disabled = config
            .servers
            .iter()
            .filter(|(_, s)| s.disabled)
            .map(|(k, _)| k.clone())
            .collect();
        Self {
            servers,
            disabled,
            state: OnceCell::new(),
        }
    }

    /// The catalog of every reachable tool, connecting first if needed.
    pub async fn catalog(&self) -> Arc<Catalog> {
        self.connected().await.catalog.clone()
    }

    async fn connected(&self) -> &Connected {
        self.state
            .get_or_init(|| async {
                let attempts = self
                    .servers
                    .iter()
                    .map(|(name, cfg)| async move { (name.clone(), connect(name, cfg).await) });
                let mut clients = HashMap::new();
                let mut catalog = Catalog {
                    disabled: self.disabled.clone(),
                    ..Catalog::default()
                };
                for (name, result) in futures::future::join_all(attempts).await {
                    match result {
                        Ok((client, tools)) => {
                            let tools = tools
                                .into_iter()
                                .map(|t| {
                                    (
                                        t.name.to_string(),
                                        t.description.map(|d| d.to_string()).unwrap_or_default(),
                                        Value::Object((*t.input_schema).clone()),
                                        t.output_schema.map(|s| Value::Object((*s).clone())),
                                    )
                                })
                                .collect();
                            catalog.add_server(&name, tools);
                            clients.insert(name, Arc::new(client));
                        }
                        Err(e) => {
                            tracing::warn!(server = %name, "unavailable: {e:#}");
                            catalog.unavailable.insert(name, format!("{e:#}"));
                        }
                    }
                }
                Connected {
                    clients,
                    catalog: Arc::new(catalog),
                }
            })
            .await
    }

    /// Calls a tool on its server and turns the reply into one JSON value.
    ///
    /// Structured content wins; otherwise text blocks are parsed as JSON when
    /// they are JSON. A reply marked as an error becomes an `Err`.
    pub async fn call(&self, server: &str, tool: &str, args: Value) -> Result<Value> {
        let connected = self.connected().await;
        let client = connected
            .clients
            .get(server)
            .with_context(|| format!("server {server} is not connected"))?;
        let arguments = match args {
            Value::Object(map) => map,
            Value::Null => Default::default(),
            other => bail!("{tool} takes an object of named arguments, not {other}"),
        };
        let result = client
            .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments))
            .await?;
        let reply = serde_json::to_value(&result)?;
        let is_error = reply
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let blocks: Vec<Value> = reply
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if is_error {
            let text: Vec<String> = blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(String::from))
                .collect();
            bail!(
                "{}",
                if text.is_empty() {
                    "the tool reported an error".to_string()
                } else {
                    text.join("\n")
                }
            );
        }
        if let Some(structured) = reply.get("structuredContent").filter(|v| !v.is_null()) {
            return Ok(structured.clone());
        }
        let mut values: Vec<Value> = blocks.into_iter().map(block_value).collect();
        Ok(match values.len() {
            0 => Value::Null,
            1 => values.remove(0),
            _ => Value::Array(values),
        })
    }

    /// Shuts every connection down.
    pub async fn close(&self) {
        if let Some(connected) = self.state.get() {
            for client in connected.clients.values() {
                client.cancellation_token().cancel();
            }
        }
    }
}

/// A text block becomes its parsed JSON, or its string; other blocks stay as they are.
fn block_value(block: Value) -> Value {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => {
            let text = block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            serde_json::from_str(text).unwrap_or_else(|_| json!(text))
        }
        _ => block,
    }
}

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

    /// Reads `stderr` for the child's whole life, so it never blocks on a full pipe.
    fn spawn_reader(&self, server: &str, stderr: tokio::process::ChildStderr) {
        let tail = self.clone();
        let server = server.to_string();
        let echo = std::env::var_os("PTC_DEBUG").is_some();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                tracing::debug!(server = %server, "stderr: {line}");
                if echo {
                    eprintln!("[{server}] {line}");
                }
                if let Ok(mut lines) = tail.lines.lock() {
                    if lines.len() == STDERR_KEPT {
                        lines.pop_front();
                    }
                    lines.push_back(line);
                }
            }
            let _ = tail.closed_tx.send(true);
        });
    }

    /// The reason's stderr suffix: the last few lines, redacted and cut short.
    /// Waits briefly for lines still in flight when the server has just died.
    async fn explain(&self) -> String {
        let mut closed = self.closed.clone();
        let _ = tokio::time::timeout(STDERR_SETTLE, closed.wait_for(|c| *c)).await;
        let lines = self.lines.lock().map(|l| l.clone()).unwrap_or_default();
        let nonblank: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        let first = nonblank.len().saturating_sub(STDERR_SHOWN);
        let shown: Vec<String> = nonblank[first..]
            .iter()
            .map(|l| redact(l.trim()).chars().take(STDERR_LINE_CHARS).collect())
            .collect();
        if shown.is_empty() {
            String::new()
        } else {
            format!(" (server stderr: {})", shown.join(" | "))
        }
    }
}

/// Connects one server and lists its tools, within [`CONNECT_TIMEOUT`].
/// A stdio server's last stderr lines are added to any failure, since they
/// usually say why it died.
async fn connect(name: &str, cfg: &ServerConfig) -> Result<(Client, Vec<rmcp::model::Tool>)> {
    let tail = StderrTail::new();
    let result = tokio::time::timeout(CONNECT_TIMEOUT, open(name, cfg, &tail))
        .await
        .unwrap_or_else(|_| Err(anyhow!("timed out after {}s", CONNECT_TIMEOUT.as_secs())));
    match result {
        Ok(ok) => Ok(ok),
        Err(e) if cfg.command.is_some() && cfg.url.is_none() => {
            Err(anyhow!("{e:#}{}", tail.explain().await))
        }
        Err(e) => Err(e),
    }
}

async fn open(
    name: &str,
    cfg: &ServerConfig,
    tail: &StderrTail,
) -> Result<(Client, Vec<rmcp::model::Tool>)> {
    let client = if let Some(url) = &cfg.url {
        let mut headers = HashMap::new();
        for (k, v) in &cfg.headers {
            headers.insert(
                http::HeaderName::try_from(k.as_str())?,
                http::HeaderValue::try_from(v.as_str())?,
            );
        }
        let config =
            StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(headers);
        ().serve(StreamableHttpClientTransport::from_config(config))
            .await
            .map_err(init_error)?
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
            tail.spawn_reader(name, stderr);
        }
        ().serve(transport).await.map_err(init_error)?
    } else {
        bail!("needs either `command` or `url`");
    };
    let tools = client.list_all_tools().await?;
    Ok((client, tools))
}

/// Turns a failed handshake into a reason a model can act on.
///
/// rmcp's own text for a 401 is "Send message error Transport [<Rust type
/// path>] error: Auth required, when send initialize request". This matches
/// the error type (`is_authorization_required`), not the text. Any other
/// transport failure keeps its cause but drops the type path.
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

/// Hides secrets in text from a server before it reaches the model: bearer
/// tokens, values after `token=`, `key=`, `secret=` and `password=`, `sk-` and
/// `ghp_` tokens, and any run of 24 or more letters and digits mixing both.
/// Ordinary words, paths and URLs stay readable.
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

    /// An https upstream must reach the network. Without a TLS backend in
    /// reqwest, every https URL was rejected ("scheme is not http") before
    /// any connection was tried. rmcp hides that cause in its error text, so
    /// the test checks behaviour instead: a plain TCP listener must see the
    /// client connect and start a TLS handshake.
    #[tokio::test]
    async fn https_upstream_attempts_a_tls_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let port = listener.local_addr().expect("local addr").port();
        let cfg = ServerConfig {
            url: Some(format!("https://127.0.0.1:{port}/mcp")),
            ..Default::default()
        };
        let attempt = tokio::spawn(async move { connect("t", &cfg).await.map(|_| ()) });
        let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
        attempt.abort();
        assert!(
            accepted.is_ok(),
            "https upstream never opened a connection; reqwest has no TLS backend"
        );
    }

    /// A 401 with a Bearer challenge becomes the readable sign-in reason, with
    /// no Rust type path in it. Plain http, so no TLS is needed.
    #[tokio::test]
    async fn auth_required_becomes_a_readable_reason() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let port = listener.local_addr().expect("local addr").port();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        let cfg = ServerConfig {
            url: Some(format!("http://127.0.0.1:{port}/mcp")),
            ..Default::default()
        };
        let err = connect("t", &cfg).await.map(|_| ()).expect_err("401");
        server.abort();
        let text = format!("{err:#}");
        assert!(text.starts_with("needs a sign-in (OAuth)"), "{text}");
        assert!(text.contains("config headers"), "{text}");
        assert!(!text.contains("rmcp::"), "{text}");
    }

    /// A closed port fails as a connection error, not a hang or a panic.
    #[tokio::test]
    async fn https_upstream_on_closed_port_errors() {
        let cfg = ServerConfig {
            url: Some("https://127.0.0.1:9/mcp".to_string()),
            ..Default::default()
        };
        assert!(connect("t", &cfg).await.is_err());
    }

    /// A server that explains itself on stderr and exits: the reason shows up
    /// in its unavailable message.
    #[tokio::test]
    async fn stdio_failure_includes_stderr() {
        let cfg = ServerConfig {
            command: Some("sh".to_string()),
            args: vec![
                "-c".to_string(),
                "echo 'sign-in expired' >&2; exit 1".to_string(),
            ],
            ..Default::default()
        };
        let err = connect("t", &cfg)
            .await
            .expect_err("sh is not an MCP server");
        let text = format!("{err:#}");
        assert!(text.contains("sign-in expired"), "{text}");
    }

    #[test]
    fn redact_hides_bearer_and_named_values() {
        assert_eq!(
            redact("Authorization: Bearer abc.def"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            redact("url?token=abc123&x=1 api_key=hunter2 secret=s password=p"),
            "url?token=[redacted]&x=1 api_key=[redacted] secret=[redacted] password=[redacted]"
        );
    }

    #[test]
    fn redact_hides_prefixed_and_long_mixed_tokens() {
        assert_eq!(
            redact("using sk-abcdefghijklmnop now"),
            "using [redacted] now"
        );
        assert_eq!(redact("ghp_abcdefghijklmnopqrstuvwxyz0123"), "[redacted]");
        assert_eq!(
            redact("id a1b2c3d4e5f6a1b2c3d4e5f6a1b2 end"),
            "id [redacted] end"
        );
        // 24+ letters with no digits, and 24+ digits with no letters, are not secrets.
        assert_eq!(
            redact("abcdefghijklmnopqrstuvwxyz"),
            "abcdefghijklmnopqrstuvwxyz"
        );
        assert_eq!(
            redact("123456789012345678901234567"),
            "123456789012345678901234567"
        );
    }

    #[test]
    fn redact_keeps_ordinary_text() {
        for text in [
            "request failed: redirected to /azure_auth/login",
            "see https://example.com/docs/page-1?x=2 for details",
            "/Users/me/projects/my-app/src/main.rs:42: sk-learn is fine",
            "",
        ] {
            assert_eq!(redact(text), text);
        }
    }
}
