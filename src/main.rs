//! ptc: programmatic tool calling for Claude Code and Codex.
//!
//! The model writes JavaScript that chains calls to MCP tools and command-line
//! programs; ptc runs it in an embedded QuickJS engine and returns only the
//! script's result. `ptc serve` is the MCP server the coding agents connect
//! to; the other subcommands run the same machinery from a terminal.

mod catalog;
mod config;
mod scripts;
mod upstream;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::config::{Config, ImportSource};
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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PTC_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let config_path = config::config_path(cli.config.as_deref());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run(cli.command, config_path))
}

async fn run(command: Command, config_path: PathBuf) -> Result<()> {
    let config = Config::load(&config_path)?;
    let upstreams = Upstreams::new(&config);
    let scripts = Scripts::new(config.scripts_dir());
    match command {
        Command::Search { query } => {
            print!("{}", upstreams.catalog().await.search(&query, 50));
            upstreams.close().await;
            Ok(())
        }
        Command::Describe { names } => {
            print!("{}", upstreams.catalog().await.describe(&names));
            upstreams.close().await;
            Ok(())
        }
        Command::Scripts => {
            println!("{}", scripts.listing());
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
