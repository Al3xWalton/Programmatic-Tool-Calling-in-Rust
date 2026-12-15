//! ptc: programmatic tool calling for Claude Code and Codex.
//!
//! The model writes JavaScript that chains calls to MCP tools and command-line
//! programs; ptc runs it in an embedded QuickJS engine and returns only the
//! script's result. `ptc serve` is the MCP server the coding agents connect
//! to; the other subcommands run the same machinery from a terminal.

mod catalog;
mod config;
mod engine;
mod host;
mod scripts;
mod server;
mod upstream;

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::{Config, ImportSource};
use crate::host::Host;
use crate::scripts::Scripts;
use crate::upstream::Upstreams;

#[derive(Parser)]
#[command(
    name = "ptc",
    version,
    about = "Programmatic tool calling for Claude Code and Codex"
)]
struct Cli {
    /// Config file (default ~/.ptc/config.toml, or $PTC_CONFIG).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run as an MCP server on stdio (what Claude Code and Codex start).
    Serve,
    /// Run a script file (or stdin with `-`) and print its result.
    Exec {
        /// Path to a .js file, or - for stdin.
        file: String,
        /// Input for the script, as JSON.
        #[arg(long, default_value = "{}")]
        args: String,
        /// Time limit in milliseconds.
        #[arg(long, default_value_t = 120_000)]
        timeout_ms: u64,
    },
    /// Run a saved script.
    Run {
        /// The script's name.
        name: String,
        /// Input for the script, as JSON.
        #[arg(long, default_value = "{}")]
        args: String,
        /// Time limit in milliseconds.
        #[arg(long, default_value_t = 120_000)]
        timeout_ms: u64,
    },
    /// Search the tools of every configured MCP server.
    Search {
        /// Words to search for; empty lists namespaces.
        #[arg(default_value = "")]
        query: String,
    },
    /// Print TypeScript signatures for tools or namespaces.
    Describe {
        /// "namespace.tool" or "namespace".
        names: Vec<String>,
    },
    /// List saved scripts.
    Scripts,
    /// Copy MCP servers from Claude Code and/or Codex into ptc's config.
    Import {
        /// Where to read servers from.
        #[arg(long, value_enum, default_value = "all")]
        from: ImportSource,
        /// Project directory for Claude Code's per-project servers and .mcp.json.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Replace servers that already exist in ptc's config.
        #[arg(long)]
        overwrite: bool,
    },
    /// Print how to add ptc to Claude Code and Codex.
    Setup,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Unavailable servers are already named in search results, so terminal
    // commands stay silent about them. `serve` keeps one warn line per server
    // because Claude Code stores an MCP server's stderr in its logs. rmcp is
    // off by default: its ERROR/WARN lines repeat a failed server's error.
    // PTC_LOG, when set, overrides both.
    let default_filter = if matches!(cli.command, Command::Serve) {
        "warn,rmcp=off"
    } else {
        "error,ptc::upstream=off,rmcp=off"
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PTC_LOG")
                .unwrap_or_else(|_| default_filter.into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let config_path = config::config_path(cli.config.as_deref());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run(cli.command, config_path))
}

async fn run(command: Command, config_path: PathBuf) -> Result<()> {
    let config = Config::load(&config_path)?;
    let host = Arc::new(Host {
        upstreams: Arc::new(Upstreams::new(&config)),
        scripts: Scripts::new(config.scripts_dir()),
        cli: config.cli.clone(),
        runtime: tokio::runtime::Handle::current(),
    });
    match command {
        Command::Serve => server::serve(host).await,
        Command::Exec {
            file,
            args,
            timeout_ms,
        } => {
            let code = if file == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s
            } else {
                std::fs::read_to_string(&file).with_context(|| format!("reading {file}"))?
            };
            exec(&host, code, &args, timeout_ms).await
        }
        Command::Run {
            name,
            args,
            timeout_ms,
        } => {
            let Some(code) = host.scripts.source(&name) else {
                bail!("no saved script named {name}")
            };
            exec(&host, code, &args, timeout_ms).await
        }
        Command::Search { query } => {
            print!("{}", host.upstreams.catalog().await.search(&query, 50));
            host.upstreams.close().await;
            Ok(())
        }
        Command::Describe { names } => {
            print!("{}", host.upstreams.catalog().await.describe(&names));
            host.upstreams.close().await;
            Ok(())
        }
        Command::Scripts => {
            println!("{}", host.scripts.listing());
            Ok(())
        }
        Command::Import {
            from,
            project,
            overwrite,
        } => import(config, &config_path, from, project, overwrite),
        Command::Setup => {
            setup(&config_path);
            Ok(())
        }
    }
}

async fn exec(host: &Arc<Host>, code: String, args: &str, timeout_ms: u64) -> Result<()> {
    let args: serde_json::Value = serde_json::from_str(args).context("--args must be JSON")?;
    let catalog = host.upstreams.catalog().await;
    let outcome = engine::execute(
        host.clone(),
        catalog,
        code,
        args,
        Duration::from_millis(timeout_ms),
    )
    .await;
    host.upstreams.close().await;
    let (ok, body) = server::render(&outcome);
    println!("{body}");
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

fn import(
    mut config: Config,
    path: &std::path::Path,
    from: ImportSource,
    project: Option<PathBuf>,
    overwrite: bool,
) -> Result<()> {
    let project = match project {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    let found = config::discover(from, &project);
    if found.is_empty() {
        println!("No MCP servers found to import.");
        return Ok(());
    }
    let mut added = 0;
    for (name, server, origin) in found {
        if config.servers.contains_key(&name) && !overwrite {
            println!("skip  {name} (already in ptc's config; --overwrite replaces it)");
            continue;
        }
        println!("add   {name}  from {origin}");
        config.servers.insert(name, server);
        added += 1;
    }
    if added > 0 {
        config.save(path)?;
        println!("\nSaved {added} server(s) to {}.", path.display());
        println!(
            "You can now remove them from Claude Code / Codex so the model reaches them through ptc only."
        );
    }
    Ok(())
}

fn setup(config_path: &std::path::Path) {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "ptc".into());
    println!(
        r#"1. Put your MCP servers in ptc's config ({config}):
     ptc import            # copies them from Claude Code and Codex

2. Add ptc to Claude Code:
     claude mcp add --scope user ptc -- {exe} serve

3. Add ptc to Codex (~/.codex/config.toml):
     [mcp_servers.ptc]
     command = "{exe}"
     args = ["serve"]

4. Check it works:
     ptc search ""
     echo 'return (await cli.git(["--version"])).stdout' | ptc exec -
"#,
        config = config_path.display(),
    );
}
