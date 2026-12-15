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
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;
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

    /// Shuts every connection down.
    pub async fn close(&self) {
        if let Some(connected) = self.state.get() {
            for client in connected.clients.values() {
                client.cancellation_token().cancel();
            }
        }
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
