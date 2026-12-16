//! The `ptc` binary: `ptc serve` runs Code Mode's `codeMcpServer` over stdio,
//! wrapping the MCP servers in ptc's config.
//!
//! `config` and `upstream` are modules of the binary, not the library: they
//! are ptc's own, not part of Code Mode's API.

mod auth;
mod auth_cli;
mod build;
mod config;
mod durable;
mod install;
mod update;
mod upstream;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use ptc::executor::{QuickJsExecutor, QuickJsExecutorOptions};
use ptc::mcp::{CodeMcpServerOptions, code_mcp_server};
use ptc::proxy_tool::FacetHost;
use ptc::runtime_handle::{CreateCodemodeRuntimeOptions, create_codemode_runtime};
use ptc::truncate::truncate_result;
use rmcp::ServiceExt;

#[derive(Parser)]
#[command(name = "ptc", version = build::VERSION_LINE, about)]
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
        /// Run scripts on the durable runtime: each connected server is a global
        /// (`demo.add({...})`), every run and tool call is recorded in a SQLite
        /// database, and `codemode.search` and `codemode.describe` find tools.
        #[arg(long)]
        durable: bool,
        /// Directory for the durable runtime's database (default:
        /// ~/.ptc/runtime). It holds tool arguments and results, so it is
        /// created readable by its owner only; ptc refuses to start if it
        /// is open to group or others.
        #[arg(long, value_name = "PATH", requires = "durable")]
        db_dir: Option<PathBuf>,
    },
    /// Check for a newer ptc on GitHub, and with --apply install it.
    Update {
        /// Pull the newest main and reinstall (`git pull --ff-only` and
        /// `make install`). Refuses a clone with uncommitted changes, on
        /// another branch or on a detached HEAD.
        #[arg(long)]
        apply: bool,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Sign in to `url` servers that need a browser sign-in (OAuth).
    Auth {
        /// Config file (default: $PTC_CONFIG, else ~/.ptc/config.toml).
        #[arg(long, value_name = "PATH", global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Work with ptc's MCP registration.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Sign in to one `url` server from the config, in your browser.
    Login {
        /// The server's name in the config.
        server: String,
        /// Print the sign-in address instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show which `url` servers are signed in. It makes no network calls and
    /// never prints a token.
    Status {
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete one server's stored sign-in.
    Logout {
        /// The server's name in the config.
        server: String,
    },
}

#[derive(Subcommand)]
enum McpCommand {
    /// Print how to register `ptc serve` with an agent client. It only
    /// prints: nothing is written and no client is run.
    Install {
        /// The client to print the registration for.
        #[arg(long, value_enum)]
        client: install::Client,
        /// Register `ptc serve --durable`.
        #[arg(long)]
        durable: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Serve {
            config,
            timeout,
            durable,
            db_dir,
        } => serve(config, timeout, durable, db_dir).await,
        Command::Update { apply, json } => update::run(apply, json),
        Command::Auth { config, command } => match command {
            AuthCommand::Login { server, no_browser } => {
                auth_cli::login(config, &server, no_browser).await
            }
            AuthCommand::Status { json } => auth_cli::status(config, json),
            AuthCommand::Logout { server } => auth_cli::logout(config, &server),
        },
        Command::Mcp {
            command: McpCommand::Install { client, durable },
        } => install::run(client, durable),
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
async fn serve(
    config_flag: Option<PathBuf>,
    timeout: Option<u64>,
    durable: bool,
    db_dir: Option<PathBuf>,
) -> Result<()> {
    let loaded = match config::default_path(config_flag) {
        Some(path) => config::load(&path)?,
        None => config::Loaded::default(),
    };
    for problem in &loaded.problems {
        eprintln!("ptc: {problem}");
    }
    for notice in &loaded.notices {
        eprintln!("ptc: {notice}");
    }

    let executor = Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions {
        timeout,
        ..Default::default()
    }));
    if durable {
        let dir = runtime_dir(db_dir)?;
        let server = durable_server(&loaded.servers, executor, &dir).await?;
        return serve_stdio(server).await;
    }

    let hub = upstream::Hub::connect(&loaded.servers).await;
    if hub.server_count() == 0 {
        eprintln!("ptc: no MCP servers connected; the code tool has no upstream tools");
    }
    let server = code_mcp_server(CodeMcpServerOptions {
        server: hub,
        executor,
        description: Some(PLAIN_DESCRIPTION.to_string()),
    })
    .await
    .map_err(|e| anyhow!(e))
    .context("starting the code server")?;

    serve_stdio(server).await
}

// ptc deviation from Code Mode's default template (mcp.rs `CODE_DESCRIPTION`):
// the same sentences, but with the instructions and `{{example}}` first and
// the generated `{{types}}` last. With hundreds of tools `{{types}}` runs to
// hundreds of KB, the client cuts a description that long, and the model
// never saw how to call the tools. Plain mode only; durable has its own.
const PLAIN_DESCRIPTION: &str = "Execute code to achieve a goal.

Write an async arrow function in JavaScript that returns the result.
Do NOT use TypeScript syntax \u{2014} no type annotations, interfaces, or generics.
Do NOT define named functions then call them \u{2014} just write the arrow function body directly.
Tools are called as codemode.<server>_<tool>(input), each taking one input object; the names are listed below.

{{example}}

Available:
{{types}}";

/// Serves `handler` on stdio until the client leaves.
async fn serve_stdio<H: rmcp::ServerHandler>(handler: H) -> Result<()> {
    let running = handler
        .serve(rmcp::transport::stdio())
        .await
        .context("serving on stdio")?;
    running.waiting().await.context("serving on stdio")?;
    Ok(())
}

/// The runtime directory: `--db-dir`, else `~/.ptc/runtime`, created with
/// mode 0700 on Unix when missing (the database holds tool arguments and
/// results). A directory that already exists keeps its permissions, but must
/// not give group or others any access.
fn runtime_dir(flag: Option<PathBuf>) -> Result<PathBuf> {
    let dir = flag
        .or_else(|| dirs::home_dir().map(|h| h.join(".ptc").join("runtime")))
        .ok_or_else(|| anyhow!("no home directory; pass --db-dir"))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    // The database holds tool arguments and results, so the directory must be
    // private. An existing directory is never chmod-ed here: `--db-dir .`
    // must not change the user's folder.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} is accessible to other users (mode {:o}); run `chmod 700 \"{}\"` or pass another --db-dir",
                dir.display(),
                mode & 0o777,
                dir.display()
            );
        }
    }
    Ok(dir)
}

/// Connects the servers as connectors and opens the durable runtime in `dir`.
/// Expires stale runs once, at startup: there is no background loop.
async fn durable_server(
    servers: &std::collections::BTreeMap<String, config::ServerConfig>,
    executor: Arc<QuickJsExecutor>,
    dir: &std::path::Path,
) -> Result<durable::DurableServer> {
    let connectors = upstream::connect_connectors(servers).await;
    if connectors.is_empty() {
        eprintln!("ptc: no MCP servers connected; the code tool has no upstream tools");
    }
    let handle = create_codemode_runtime(CreateCodemodeRuntimeOptions {
        ctx: Arc::new(FacetHost::directory(dir)),
        connectors,
        executor,
        name: None,
        max_executions: None,
        // Code Mode's doc on `transformResult`: `(r) => truncateResult(r)` to
        // cap response size; the raw result stays on the audit trail.
        transform_result: Some(Arc::new(|result| {
            Box::pin(async move { Ok(result.map(|r| truncate_result(&r, None).into_owned())) })
        })),
    })
    .map_err(|e| anyhow!(e))
    .context("starting the durable runtime")?;
    let expired = handle
        .expire_paused(None)
        .await
        .map_err(|e| anyhow!(e))
        .with_context(|| format!("opening the runtime database in {}", dir.display()))?;
    if !expired.is_empty() {
        eprintln!(
            "ptc: expired {} stale run(s) left over from earlier sessions",
            expired.len()
        );
    }
    durable::DurableServer::new(handle)
        .map_err(|e| anyhow!(e))
        .context("starting the code server")
}
