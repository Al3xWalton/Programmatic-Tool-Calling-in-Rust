//! What scripts can reach: MCP tools, command-line programs, saved scripts and
//! a timer. The JavaScript engine calls [`Host::call`] for every operation.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::config::CliConfig;
use crate::scripts::Scripts;
use crate::upstream::Upstreams;

/// Everything a running script can call into.
pub struct Host {
    /// The user's MCP servers.
    pub upstreams: Arc<Upstreams>,
    /// Saved scripts.
    pub scripts: Scripts,
    /// Limits for command-line programs.
    pub cli: CliConfig,
    /// The runtime that owns the MCP connections; every operation runs there.
    pub runtime: tokio::runtime::Handle,
}

/// Counts the tool calls one execution made.
#[derive(Default)]
pub struct CallCounter(AtomicUsize);

impl CallCounter {
    /// Calls made so far.
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

impl Host {
    /// Runs one operation and returns `{"ok":true,"value":...}` or
    /// `{"ok":false,"error":"..."}` as JSON text, which the prelude unwraps.
    pub async fn call(
        self: &Arc<Self>,
        counter: &CallCounter,
        namespace: String,
        name: String,
        args: String,
    ) -> String {
        let this = self.clone();
        if namespace != "ptc" {
            counter.0.fetch_add(1, Ordering::Relaxed);
        }
        let job = self.runtime.spawn(async move {
            let args: Value = serde_json::from_str(&args).context("arguments were not JSON")?;
            this.dispatch(&namespace, &name, args).await
        });
        let envelope = match job.await {
            Ok(Ok(value)) => json!({ "ok": true, "value": value }),
            Ok(Err(e)) => json!({ "ok": false, "error": format!("{e:#}") }),
            Err(e) => json!({ "ok": false, "error": format!("the call stopped: {e}") }),
        };
        envelope.to_string()
    }

    async fn dispatch(&self, namespace: &str, name: &str, args: Value) -> Result<Value> {
        match namespace {
            "cli" => match name {
                "run" => run_command(&self.cli, serde_json::from_value(args)?).await,
                "sh" => {
                    let mut req: ShRequest = serde_json::from_value(args)?;
                    let script = std::mem::take(&mut req.script);
                    run_command(
                        &self.cli,
                        CommandRequest {
                            cmd: "sh".into(),
                            args: vec!["-c".into(), script],
                            ..req.into()
                        },
                    )
                    .await
                }
                other => bail!("cli has no operation {other}"),
            },
            "ptc" => match name {
                "sleep" => {
                    let ms = args
                        .get("ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .min(600_000);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    Ok(Value::Null)
                }
                other => bail!("unknown ptc operation {other}"),
            },
            _ => {
                let catalog = self.upstreams.catalog().await;
                let Some(tool) = catalog.get(namespace, name) else {
                    bail!("{namespace}.{name} is not a tool; use search to find tools");
                };
                self.upstreams
                    .call(&tool.server, &tool.original, args)
                    .await
            }
        }
    }
}

/// `cli.run(cmd, args, opts)`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandRequest {
    /// The program, found on PATH.
    pub cmd: String,
    /// Its arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Text written to its stdin.
    #[serde(default)]
    pub stdin: Option<String>,
    /// Working directory; defaults to ptc's own.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Extra environment variables.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Time limit in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// `cli.sh(script, opts)`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShRequest {
    script: String,
    #[serde(default)]
    stdin: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

impl From<ShRequest> for CommandRequest {
    fn from(r: ShRequest) -> Self {
        Self {
            cmd: String::new(),
            args: Vec::new(),
            stdin: r.stdin,
            cwd: r.cwd,
            env: r.env,
            timeout_ms: r.timeout_ms,
        }
    }
}

/// Runs a program and returns `{code, ok, stdout, stderr}`. A non-zero exit is
/// not an error: the script decides what it means.
pub async fn run_command(limits: &CliConfig, req: CommandRequest) -> Result<Value> {
    let mut cmd = tokio::process::Command::new(&req.cmd);
    cmd.args(&req.args)
        .envs(&req.env)
        .stdin(if req.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = &req.cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not run {}", req.cmd))?;
    if let Some(input) = req.stdin {
        let mut stdin = child.stdin.take().context("stdin")?;
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
        });
    }
    let max = limits.max_output_bytes;
    let out = tokio::spawn(read_capped(child.stdout.take().context("stdout")?, max));
    let err = tokio::spawn(read_capped(child.stderr.take().context("stderr")?, max));
    let limit = Duration::from_millis(req.timeout_ms.unwrap_or(limits.timeout_ms));
    let status = match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            let _ = child.kill().await;
            bail!("{} timed out after {} ms", req.cmd, limit.as_millis());
        }
    };
    let stdout = out.await??;
    let stderr = err.await??;
    let code = status.code();
    Ok(json!({ "code": code, "ok": status.success(), "stdout": stdout, "stderr": stderr }))
}

/// Reads a stream to its end, keeping at most `max` bytes.
async fn read_capped(mut stream: impl AsyncRead + Unpin, max: usize) -> Result<String> {
    let mut kept = Vec::new();
    let mut dropped = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let room = max.saturating_sub(kept.len());
        kept.extend_from_slice(&buf[..n.min(room)]);
        dropped += n.saturating_sub(room);
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if dropped > 0 {
        text.push_str(&format!("\n[ptc: {dropped} more bytes cut off]"));
    }
    Ok(text)
}
