//! ptc's configuration: which MCP servers to connect to, where saved scripts
//! live, and limits for command-line tools.
//!
//! The file is TOML, by default `~/.ptc/config.toml` (override with `--config`
//! or `PTC_CONFIG`). `ptc import` fills it from Claude Code's and Codex's own
//! MCP settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The whole configuration file.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Where saved scripts are kept. Defaults to `~/.ptc/scripts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scripts_dir: Option<PathBuf>,
    /// Limits for `cli.*` calls.
    #[serde(default)]
    pub cli: CliConfig,
    /// MCP servers, keyed by the namespace scripts use (`github.create_issue(...)`).
    #[serde(default)]
    pub servers: BTreeMap<String, ServerConfig>,
}

/// One MCP server: either a command to spawn (stdio) or a URL (streamable HTTP).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Program to run for a stdio server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Arguments for `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables for `command`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Working directory for `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// URL of a streamable-HTTP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Extra HTTP headers, e.g. `Authorization = "Bearer ..."`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Skip this server without deleting its entry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

/// Limits for command-line tools run from scripts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliConfig {
    /// Default time limit for one command, in milliseconds.
    #[serde(default = "default_cli_timeout_ms")]
    pub timeout_ms: u64,
    /// Bytes of stdout and of stderr kept per command; the rest is cut off.
    #[serde(default = "default_cli_max_output")]
    pub max_output_bytes: usize,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            timeout_ms: default_cli_timeout_ms(),
            max_output_bytes: default_cli_max_output(),
        }
    }
}

fn default_cli_timeout_ms() -> u64 {
    120_000
}

fn default_cli_max_output() -> usize {
    1024 * 1024
}

/// `~/.ptc`, ptc's home directory.
pub fn home_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ptc")
}

/// The config path: `--config`, else `PTC_CONFIG`, else `~/.ptc/config.toml`.
pub fn config_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(p) = std::env::var("PTC_CONFIG") {
        return PathBuf::from(p);
    }
    home_dir().join("config.toml")
}

impl Config {
    /// Loads the config, or an empty one if the file doesn't exist yet.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("reading {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Writes the config. It can hold tokens, so it is readable by its owner only.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// Where saved scripts live.
    pub fn scripts_dir(&self) -> PathBuf {
        self.scripts_dir
            .clone()
            .unwrap_or_else(|| home_dir().join("scripts"))
    }
}

/// Where `import` reads MCP server definitions from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ImportSource {
    /// Claude Code: `~/.claude.json` (user and per-project servers) and `./.mcp.json`.
    Claude,
    /// Codex: `~/.codex/config.toml`.
    Codex,
    /// Both.
    All,
}

/// Servers found by `import`, before they are merged into the config.
pub fn discover(source: ImportSource, project_dir: &Path) -> Vec<(String, ServerConfig, String)> {
    let mut found = Vec::new();
    if matches!(source, ImportSource::Claude | ImportSource::All) {
        found.extend(discover_claude(project_dir));
    }
    if matches!(source, ImportSource::Codex | ImportSource::All) {
        found.extend(discover_codex());
    }
    // Never import ptc into itself.
    found.retain(|(_, s, _)| !is_ptc(s));
    found
}

fn is_ptc(server: &ServerConfig) -> bool {
    server
        .command
        .as_deref()
        .is_some_and(|c| Path::new(c).file_name().and_then(|n| n.to_str()) == Some("ptc"))
}

fn discover_claude(project_dir: &Path) -> Vec<(String, ServerConfig, String)> {
    let mut out = Vec::new();
    let home = dirs::home_dir().unwrap_or_default();
    if let Some(root) = read_json(&home.join(".claude.json")) {
        if let Some(servers) = root.get("mcpServers") {
            out.extend(claude_servers(servers, "~/.claude.json (user)"));
        }
        let key = project_dir.to_string_lossy().to_string();
        if let Some(servers) = root
            .get("projects")
            .and_then(|p| p.get(&key))
            .and_then(|p| p.get("mcpServers"))
        {
            out.extend(claude_servers(servers, "~/.claude.json (this project)"));
        }
    }
    if let Some(root) = read_json(&project_dir.join(".mcp.json"))
        && let Some(servers) = root.get("mcpServers")
    {
        out.extend(claude_servers(servers, ".mcp.json"));
    }
    out
}

fn claude_servers(
    servers: &serde_json::Value,
    origin: &str,
) -> Vec<(String, ServerConfig, String)> {
    let Some(map) = servers.as_object() else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, v)| {
            let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("stdio");
            let strings = |key: &str| -> BTreeMap<String, String> {
                v.get(key)
                    .and_then(|m| m.as_object())
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let server = match kind {
                "http" | "sse" => ServerConfig {
                    url: Some(v.get("url")?.as_str()?.to_string()),
                    headers: strings("headers"),
                    ..Default::default()
                },
                _ => ServerConfig {
                    command: Some(v.get("command")?.as_str()?.to_string()),
                    args: v
                        .get("args")
                        .and_then(|a| a.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|s| s.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default(),
                    env: strings("env"),
                    ..Default::default()
                },
            };
            Some((name.clone(), server, origin.to_string()))
        })
        .collect()
}

fn discover_codex() -> Vec<(String, ServerConfig, String)> {
    let path = dirs::home_dir()
        .unwrap_or_default()
        .join(".codex")
        .join("config.toml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(root) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Some(servers) = root.get("mcp_servers").and_then(|s| s.as_table()) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|(name, v)| {
            let t = v.as_table()?;
            let strings = |key: &str| -> BTreeMap<String, String> {
                t.get(key)
                    .and_then(|m| m.as_table())
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let mut server = ServerConfig::default();
            if let Some(url) = t.get("url").and_then(|u| u.as_str()) {
                server.url = Some(url.to_string());
                server.headers = strings("http_headers");
                // Codex names an env var holding the token; resolve it now.
                if let Some(var) = t.get("bearer_token_env_var").and_then(|b| b.as_str())
                    && let Ok(token) = std::env::var(var)
                {
                    server
                        .headers
                        .insert("Authorization".into(), format!("Bearer {token}"));
                }
            } else {
                server.command = Some(t.get("command")?.as_str()?.to_string());
                server.args = t
                    .get("args")
                    .and_then(|a| a.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                server.env = strings("env");
                server.cwd = t.get("cwd").and_then(|c| c.as_str()).map(PathBuf::from);
            }
            server.disabled = t.get("enabled").and_then(|e| e.as_bool()) == Some(false);
            Some((name.clone(), server, "~/.codex/config.toml".to_string()))
        })
        .collect()
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}
