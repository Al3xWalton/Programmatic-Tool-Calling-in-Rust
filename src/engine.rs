//! Runs model-written JavaScript in an embedded QuickJS engine.
//!
//! Each execution gets a fresh engine on its own thread, so runs share no state
//! and a stuck script can't block the server. The engine itself has no file,
//! network or process access: the only effects a script has are the calls it
//! makes through the globals the prelude defines (`<server>.<tool>()`,
//! `cli.*`, `scripts.*`, `sleep`, `console.*`), and each of those goes through
//! [`Host::call`].

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rquickjs::prelude::Async;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Ctx, Function, Promise};
use serde::Serialize;
use serde_json::Value;

use crate::catalog::Catalog;
use crate::host::{CallCounter, Host};

/// Memory one execution may use.
const MEMORY_LIMIT: usize = 512 * 1024 * 1024;
/// Most log lines kept per execution.
const MAX_LOG_LINES: usize = 200;
/// Most characters kept per log line.
const MAX_LOG_LINE: usize = 2_000;

/// What one execution produced.
#[derive(Debug, Serialize)]
pub struct Outcome {
    /// Whether the script finished without throwing.
    pub ok: bool,
    /// The script's return value (JSON), when `ok`.
    pub result: Value,
    /// The error, when not `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `console.*` output.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
    /// Tool and command calls made.
    pub calls: usize,
    /// Wall time.
    pub elapsed_ms: u128,
}

/// Sets up globals before the model's code runs. `__ptc_*` are host bindings.
const PRELUDE: &str = r#"
(() => {
  const call = async (ns, name, args) => {
    const raw = await __ptc_call(ns, name, JSON.stringify(args === undefined ? {} : args));
    const r = JSON.parse(raw);
    if (!r.ok) {
      const e = new Error(r.error);
      e.tool = `${ns}.${name}`;
      throw e;
    }
    return r.value;
  };
  const passthrough = (k) => typeof k !== "string" || k === "then" || k === "toJSON" || k === "constructor";

  for (const [ns, tools] of Object.entries(JSON.parse(__ptc_manifest))) {
    const obj = {};
    for (const t of tools) obj[t] = (args) => call(ns, t, args);
    globalThis[ns] = new Proxy(obj, {
      get(o, k) {
        if (k in o || passthrough(k)) return o[k];
        // Not a sanitised name: the host accepts the original name (`demo["list-items"]`)
        // and, for a wrong one, replies with a suggestion.
        return (args) => call(ns, k, args);
      },
    });
  }

  const run = (cmd, args = [], opts = {}) =>
    call("cli", "run", { cmd, args: typeof args === "string" ? [args] : args, ...opts });
  globalThis.cli = new Proxy(
    { run, sh: (script, opts = {}) => call("cli", "sh", { script, ...opts }) },
    { get(o, k) { if (k in o || passthrough(k)) return o[k]; return (args, opts) => run(k, args, opts); } },
  );

  globalThis.scripts = new Proxy({}, {
    get(_, name) {
      if (passthrough(name)) return undefined;
      return async (a) => {
        const src = __ptc_script_source(name);
        if (src == null) throw new Error(`no saved script named ${name}`);
        const f = (0, eval)(`(async (args) => {\n${src}\n})`);
        return f(a === undefined ? {} : a);
      };
    },
  });

  globalThis.sleep = (ms) => call("ptc", "sleep", { ms });
  globalThis.setTimeout = (fn, ms = 0, ...rest) => { sleep(ms).then(() => fn(...rest)); return 0; };

  const fmt = (v) => {
    if (typeof v === "string") return v;
    if (v instanceof Error) return `${v.name}: ${v.message}`;
    try { return JSON.stringify(v); } catch { return String(v); }
  };
  const log = (level) => (...a) => __ptc_log(level, a.map(fmt).join(" "));
  globalThis.console = { log: log("log"), info: log("info"), warn: log("warn"), error: log("error"), debug: log("debug") };

  globalThis.args = JSON.parse(__ptc_args);
})();
"#;

/// Wraps the model's code so it runs as an async function and its result comes
/// back as JSON text. The code is either an async function expression
/// (`async () => { ... }`) or the body of one.
fn wrap(code: &str) -> String {
    let trimmed = code.trim();
    let is_function = trimmed.starts_with("async (")
        || trimmed.starts_with("async(")
        || trimmed.starts_with("async function")
        || trimmed.starts_with("async args")
        || trimmed.starts_with("async ({");
    let body = if is_function {
        format!("const __f = ({trimmed}\n);\nreturn await __f(globalThis.args);")
    } else {
        format!("return await (async () => {{\n{code}\n}})();")
    };
    format!(
        "(async () => {{\n  const __r = await (async () => {{\n{body}\n}})();\n  if (__r === undefined) return 'null';\n  try {{ const s = JSON.stringify(__r); return s === undefined ? 'null' : s; }} catch (e) {{ return JSON.stringify(String(__r)); }}\n}})()"
    )
}

/// Runs `code` with `args` against `catalog`'s tools, within `timeout`.
pub async fn execute(
    host: Arc<Host>,
    catalog: Arc<Catalog>,
    code: String,
    args: Value,
    timeout: Duration,
) -> Outcome {
    let started = Instant::now();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let counter = Arc::new(CallCounter::default());
    let thread_counter = counter.clone();
    let spawned = std::thread::Builder::new()
        .name("ptc-js".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send((Err(format!("could not start the engine: {e}")), Vec::new()));
                    return;
                }
            };
            let outcome = rt.block_on(async move {
                match tokio::time::timeout(
                    timeout,
                    run(host, catalog, thread_counter, code, args, timeout),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => (
                        Err(format!("timed out after {} ms", timeout.as_millis())),
                        Vec::new(),
                    ),
                }
            });
            let _ = tx.send(outcome);
        });
    let (result, logs) = match spawned {
        Ok(_) => rx
            .await
            .unwrap_or_else(|_| (Err("the engine stopped unexpectedly".into()), Vec::new())),
        Err(e) => (Err(format!("could not start the engine: {e}")), Vec::new()),
    };
    let elapsed_ms = started.elapsed().as_millis();
    let calls = counter.get();
    match result {
        Ok(text) => Outcome {
            ok: true,
            result: serde_json::from_str(&text).unwrap_or(Value::String(text)),
            error: None,
            logs,
            calls,
            elapsed_ms,
        },
        Err(error) => Outcome {
            ok: false,
            result: Value::Null,
            error: Some(error),
            logs,
            calls,
            elapsed_ms,
        },
    }
}

type RunResult = (Result<String, String>, Vec<String>);

async fn run(
    host: Arc<Host>,
    catalog: Arc<Catalog>,
    counter: Arc<CallCounter>,
    code: String,
    args: Value,
    timeout: Duration,
) -> RunResult {
    let logs: Rc<RefCell<Vec<String>>> = Rc::default();
    let rt = match AsyncRuntime::new() {
        Ok(rt) => rt,
        Err(e) => return (Err(format!("could not start the engine: {e}")), Vec::new()),
    };
    rt.set_memory_limit(MEMORY_LIMIT).await;
    rt.set_max_stack_size(4 * 1024 * 1024).await;
    // Stops a script stuck in a loop: the deadline is checked while JS runs.
    let deadline = Instant::now() + timeout;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)))
        .await;
    let ctx = match AsyncContext::full(&rt).await {
        Ok(ctx) => ctx,
        Err(e) => return (Err(format!("could not start the engine: {e}")), Vec::new()),
    };

    let manifest = serde_json::to_string(&catalog.manifest()).unwrap_or_else(|_| "{}".into());
    let args = args.to_string();
    let log_sink = logs.clone();
    let scripts = host.scripts.clone();
    let wrapped = wrap(&code);

    let result = ctx
        .async_with(async move |ctx| -> Result<String, String> {
            install(&ctx, host, counter, log_sink, scripts, manifest, args)
                .map_err(|e| format!("engine setup failed: {e}"))?;
            ctx.eval::<(), _>(PRELUDE)
                .catch(&ctx)
                .map_err(|e| format!("prelude failed: {e}"))?;
            let promise: Promise = ctx.eval(wrapped).catch(&ctx).map_err(|e| e.to_string())?;
            promise
                .into_future::<String>()
                .await
                .catch(&ctx)
                .map_err(|e| e.to_string())
        })
        .await;
    let result = match result {
        Ok(r) => r,
        Err(e) => Err(format!("{e}")),
    };
    let logs = logs.borrow().clone();
    (result, logs)
}

fn install(
    ctx: &Ctx<'_>,
    host: Arc<Host>,
    counter: Arc<CallCounter>,
    logs: Rc<RefCell<Vec<String>>>,
    scripts: crate::scripts::Scripts,
    manifest: String,
    args: String,
) -> rquickjs::Result<()> {
    let g = ctx.globals();
    g.set(
        "__ptc_call",
        Function::new(
            ctx.clone(),
            Async(move |ns: String, name: String, args: String| {
                let host = host.clone();
                let counter = counter.clone();
                async move { Ok::<String, rquickjs::Error>(host.call(&counter, ns, name, args).await) }
            }),
        )?,
    )?;
    g.set(
        "__ptc_log",
        Function::new(ctx.clone(), move |level: String, msg: String| {
            let mut logs = logs.borrow_mut();
            if logs.len() < MAX_LOG_LINES {
                let mut line = if level == "log" {
                    msg
                } else {
                    format!("[{level}] {msg}")
                };
                if line.chars().count() > MAX_LOG_LINE {
                    line = format!(
                        "{}… [cut]",
                        line.chars().take(MAX_LOG_LINE).collect::<String>()
                    );
                }
                logs.push(line);
            } else if logs.len() == MAX_LOG_LINES {
                logs.push(format!(
                    "[ptc: more than {MAX_LOG_LINES} log lines; the rest were dropped]"
                ));
            }
        })?,
    )?;
    g.set(
        "__ptc_script_source",
        Function::new(ctx.clone(), move |name: String| scripts.source(&name))?,
    )?;
    g.set("__ptc_manifest", manifest)?;
    g.set("__ptc_args", args)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CliConfig, Config};
    use crate::scripts::Scripts;
    use crate::upstream::Upstreams;

    fn host(dir: &std::path::Path) -> Arc<Host> {
        Arc::new(Host {
            upstreams: Arc::new(Upstreams::new(&Config::default())),
            scripts: Scripts::new(dir.to_path_buf()),
            cli: CliConfig::default(),
            runtime: tokio::runtime::Handle::current(),
        })
    }

    async fn exec(code: &str) -> Outcome {
        let dir = std::env::temp_dir().join(format!("ptc-test-{}", std::process::id()));
        execute(
            host(&dir),
            Arc::new(Catalog::default()),
            code.into(),
            serde_json::json!({"n": 2}),
            Duration::from_secs(10),
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn returns_the_body_s_value_as_json() {
        let o = exec("const x = [1, 2, 3].map(n => n * args.n); return { x };").await;
        assert!(o.ok, "{o:?}");
        assert_eq!(o.result, serde_json::json!({ "x": [2, 4, 6] }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accepts_an_async_function_expression() {
        let o = exec("async (a) => a.n + 1").await;
        assert_eq!(o.result, serde_json::json!(3), "{o:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_commands_and_captures_logs() {
        let o = exec(r#"const r = await cli.echo(["hello"]); console.log("got", r.stdout.trim()); return r.ok;"#).await;
        assert!(o.ok, "{o:?}");
        assert_eq!(o.result, serde_json::json!(true));
        assert_eq!(o.logs, vec!["got hello".to_string()]);
        assert_eq!(o.calls, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_thrown_errors() {
        let o = exec("throw new Error('boom')").await;
        assert!(!o.ok);
        assert!(o.error.unwrap().contains("boom"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stops_an_endless_loop_at_the_deadline() {
        let dir = std::env::temp_dir();
        let o = execute(
            host(&dir),
            Arc::new(Catalog::default()),
            "while (true) {}".into(),
            Value::Null,
            Duration::from_millis(300),
        )
        .await;
        assert!(!o.ok);
        assert!(o.elapsed_ms < 5_000, "{o:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn awaits_sleep_and_set_timeout() {
        let o = exec(
            "await sleep(10); return await new Promise(r => setTimeout(() => r('done'), 10));",
        )
        .await;
        assert_eq!(o.result, serde_json::json!("done"), "{o:?}");
    }
}
