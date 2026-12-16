//! The `ptc` binary: `ptc serve` runs Code Mode's `codeMcpServer` over stdio,
//! wrapping the MCP servers in ptc's config.
//!
//! `config` and `upstream` are modules of the binary, not the library: they
//! are ptc's own, not part of Code Mode's API.

mod config;
mod upstream;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use ptc::executor::{QuickJsExecutor, QuickJsExecutorOptions};
use ptc::mcp::{CodeMcpServerOptions, code_mcp_server};
use rmcp::ServiceExt;

#[derive(Parser)]
#[command(name = "ptc", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the `code` tool over stdio, for Claude Code or Codex to start.
    Serve {
        /// Config file (default: $PTC_CONFIG, else ~/.ptc/config.toml).
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Execution timeout for one `code` call, in milliseconds (default 60000).
        #[arg(long, value_name = "MS")]
        timeout: Option<u64>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Serve { config, timeout } => serve(config, timeout).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ptc: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Loads the config, connects the hub and serves until the client leaves.
/// stdout belongs to the protocol, so everything said here goes to stderr.
async fn serve(config_flag: Option<PathBuf>, timeout: Option<u64>) -> Result<()> {
    let loaded = match config::default_path(config_flag) {
        Some(path) => config::load(&path)?,
        None => config::Loaded::default(),
    };
    for problem in &loaded.problems {
        eprintln!("ptc: {problem}");
    }

    let hub = upstream::Hub::connect(&loaded.servers).await;
    if hub.server_count() == 0 {
        eprintln!("ptc: no MCP servers connected; the code tool has no upstream tools");
    }

    let executor = Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions {
        timeout,
        ..Default::default()
    }));
    let server = code_mcp_server(CodeMcpServerOptions {
        server: hub,
        executor,
        description: None,
    })
    .await
    .map_err(|e| anyhow!(e))
    .context("starting the code server")?;

    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .context("serving on stdio")?;
    running.waiting().await.context("serving on stdio")?;
    Ok(())
}
