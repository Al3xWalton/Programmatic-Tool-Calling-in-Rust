//! Connections to the user's MCP servers, as an MCP client.
//!
//! Every enabled server is connected once, in parallel, when the catalog is
//! first needed; its tools are listed then. A server that fails to connect is
//! reported in search results instead of failing the whole catalog.

use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::catalog::Catalog;
use crate::config::{Config, ServerConfig};

/// How long one server may take to start and list its tools.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

type Client = RunningService<RoleClient, ()>;

/// All configured servers, connected on first use.
pub struct Upstreams {
    servers: BTreeMap<String, ServerConfig>,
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
        Self {
            servers,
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
                let attempts = self.servers.iter().map(|(name, cfg)| async move {
                    let result = tokio::time::timeout(CONNECT_TIMEOUT, connect(cfg))
                        .await
                        .unwrap_or_else(|_| {
                            Err(anyhow!("timed out after {}s", CONNECT_TIMEOUT.as_secs()))
                        });
                    (name.clone(), result)
                });
                let mut clients = HashMap::new();
                let mut catalog = Catalog::default();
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

async fn connect(cfg: &ServerConfig) -> Result<(Client, Vec<rmcp::model::Tool>)> {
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
            .await?
    } else if let Some(command) = &cfg.command {
        let cmd = tokio::process::Command::new(command).configure(|c| {
            c.args(&cfg.args).envs(&cfg.env);
            if let Some(dir) = &cfg.cwd {
                c.current_dir(dir);
            }
        });
        // Server chatter on stderr is dropped unless PTC_DEBUG is set.
        let stderr = if std::env::var_os("PTC_DEBUG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        };
        let (transport, _) = TokioChildProcess::builder(cmd)
            .stderr(stderr)
            .spawn()
            .with_context(|| format!("starting {command}"))?;
        ().serve(transport).await?
    } else {
        bail!("needs either `command` or `url`");
    };
    let tools = client.list_all_tools().await?;
    Ok((client, tools))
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
        let attempt = tokio::spawn(async move { connect(&cfg).await.map(|_| ()) });
        let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
        attempt.abort();
        assert!(
            accepted.is_ok(),
            "https upstream never opened a connection; reqwest has no TLS backend"
        );
    }

    /// A closed port fails as a connection error, not a hang or a panic.
    #[tokio::test]
    async fn https_upstream_on_closed_port_errors() {
        let cfg = ServerConfig {
            url: Some("https://127.0.0.1:9/mcp".to_string()),
            ..Default::default()
        };
        assert!(connect(&cfg).await.is_err());
    }
}
