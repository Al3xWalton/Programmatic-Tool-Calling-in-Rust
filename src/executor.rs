//! Port of packages/codemode/src/executor.ts (codemode 0.5.9, 4d40001).
//!
//! The host half of the executor: the sandbox codec, `ToolProvider`, the
//! `ExecutionGate`, connector gating and the `ToolDispatcher`.
//! `DynamicWorkerExecutor` is ported separately.

use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::codec::{parse_for_codemode, stringify_for_codemode};
use crate::executor_types::{BoxFuture, ConnectorTarget, ToolFn};
use crate::tool_types::ToolDescriptors;

// Rust port: the items below that the TypeScript keeps module-private are
// `pub` here, because the executor that uses them is ported in a later step
// and unused private items would warn until then.

// Control protocol between a connector binding (host) and the sandbox proxy.
// A binding returns `{ [CONNECTOR_CONTROL_KEY]: "pause" }` (awaiting approval /
// diverged) or `{ [CONNECTOR_CONTROL_KEY]: "error", message }` (the call threw
// on the host) instead of throwing across RPC; the generated proxy re-throws
// locally. Keep in sync with proxy-tool.ts (CONTROL_KEY / PAUSE_SENTINEL).
pub const CONNECTOR_CONTROL_KEY: &str = "__codemode_control__";
pub const PAUSE_SENTINEL_LITERAL: &str = "__CODEMODE_PAUSE__";

// Rust port: `disposeQuietly` is left out. It releases Workers handles
// eagerly; Rust drops its resources deterministically.

pub const SANDBOX_CODEC: &str = r#"
    const __CODEMODE_BINARY_TAG = "__codemode_binary_v1__";
    function __bytesToBase64(bytes) {
      let binary = "";
      const chunkSize = 0x8000;
      for (let i = 0; i < bytes.byteLength; i += chunkSize) {
        binary += String.fromCharCode(...bytes.subarray(i, Math.min(i + chunkSize, bytes.byteLength)));
      }
      return btoa(binary);
    }
    function __base64ToBytes(b64) {
      const binary = atob(b64);
      const bytes = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
      return bytes;
    }
    function __encodeCodemodeValue(value) {
      if (value instanceof Uint8Array) {
        return { [__CODEMODE_BINARY_TAG]: "Uint8Array", data: __bytesToBase64(value) };
      }
      if (value instanceof ArrayBuffer) {
        return { [__CODEMODE_BINARY_TAG]: "ArrayBuffer", data: __bytesToBase64(new Uint8Array(value)) };
      }
      if (ArrayBuffer.isView(value)) {
        return { [__CODEMODE_BINARY_TAG]: "ArrayBufferView", data: __bytesToBase64(new Uint8Array(value.buffer, value.byteOffset, value.byteLength)) };
      }
      return value;
    }
    function __decodeCodemodeValue(value) {
      if (!value || typeof value !== "object" || !(__CODEMODE_BINARY_TAG in value) || typeof value.data !== "string") return value;
      const bytes = __base64ToBytes(value.data);
      if (value[__CODEMODE_BINARY_TAG] === "ArrayBuffer") {
        return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
      }
      return bytes;
    }
    function __stringifyForCodemode(value) {
      return JSON.stringify(value, (_key, nested) => __encodeCodemodeValue(nested));
    }
    function __parseForCodemode(json) {
      return JSON.parse(json, (_key, nested) => __decodeCodemodeValue(nested));
    }
"#;

// ── ToolProvider ──────────────────────────────────────────────────────

// Rust port: `SimpleToolRecord` and `ToolSet` are left out: Rust has one tool
// record type, `ToolDescriptor`, so all tool record types accepted by a
// ToolProvider are `ToolDescriptors`.
pub type ToolProviderTools = ToolDescriptors;

/// A ToolProvider contributes tools to the codemode sandbox under a namespace.
///
/// Each provider's tools are accessible as `name.toolName()` in sandbox code.
/// If `name` is omitted, tools are exposed under the default `codemode.*` namespace.
///
/// Example (multiple providers with different namespaces):
///
/// ```text
/// createCodeTool({
///   tools: [
///     { name: "github", tools: githubTools },
///     { name: "shell", tools: shellTools },
///     { tools: aiTools }, // default "codemode" namespace
///   ],
///   executor,
/// });
/// // sandbox: github.listIssues(), shell.exec(), codemode.search()
/// ```
#[derive(Debug, Clone)]
pub struct ToolProvider {
    /// Namespace prefix in the sandbox (e.g. "state", "mcp"). Defaults to "codemode".
    pub name: Option<String>,

    /// Tools exposed as `namespace.toolName()` in the sandbox.
    pub tools: ToolProviderTools,

    /// Type declarations for the LLM. Auto-generated from `tools` if omitted.
    pub types: Option<String>,
}

// ── ExecutionGate ─────────────────────────────────────────────────────

pub const LATE_CALL_MESSAGE: &str = "The code execution finished before this tool call settled. Await every tool call before returning.";
// Rust port: the TypeScript's `LATE_CALL` symbol tells a late answer apart
// from a real result inside a generic `T`. Here `run` is generic in the same
// way, and the caller picks a `T` that can say "late" (for a tool call,
// `Err(LATE_CALL_MESSAGE)`), so no symbol is needed.

/// Bounds every sandbox→host call to the lifetime of one `execute()`.
///
/// A Dynamic Worker stays counted as in-flight while it has an outstanding
/// RPC call to the host. If sandbox code returns without awaiting a tool call
/// (`async () => { conn.ping(); return 1 }`), that call would otherwise keep
/// the sandbox's request open until the host settles it — possibly never —
/// and the Durable Object runs into the Dynamic Worker concurrency limit after
/// a handful of executions.
///
/// Once the execution settles the gate closes: calls still in flight — and
/// calls that only reach the host afterwards — are answered immediately with a
/// "late" value. The host-side work itself is not cancelled (a fire-and-forget
/// call still runs, as before); the sandbox just no longer waits on it, and
/// any sandbox continuation chained on the call sees the "late" error.
pub struct ExecutionGate {
    // Rust port: a `watch` channel holds the closed flag and wakes every
    // waiting `run` when it flips. It plays the part of the TypeScript's
    // `#closed` flag and `#whenClosed` promise together: a late subscriber
    // still sees `true`, so no wake-up can be missed.
    closed: watch::Sender<bool>,
}

impl Default for ExecutionGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionGate {
    pub fn new() -> Self {
        ExecutionGate {
            closed: watch::Sender::new(false),
        }
    }

    pub fn close(&self) {
        // `send_replace` stores the value even when nobody is subscribed, and
        // closing twice is harmless.
        self.closed.send_replace(true);
    }

    /// Runs `work`, answering with `late()` instead if the gate is (or gets)
    /// closed first. Needs a tokio runtime.
    pub async fn run<T, W, Fut>(&self, work: W, late: impl FnOnce() -> T) -> T
    where
        T: Send + 'static,
        W: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
    {
        // Rust port: the TypeScript starts the work and keeps its promise
        // running whatever the gate answers. Here the work is spawned on the
        // tokio runtime, so it runs to completion even after `run` has
        // returned `late()`. Like `Promise.resolve().then(work)`, it starts
        // even when the gate is already closed. Dropping the join handle
        // detaches the task: a work that loses the race and fails later
        // (returns an `Err`) is dropped without being reported anywhere.
        let pending = tokio::spawn(async move { work().await });
        if *self.closed.borrow() {
            return late();
        }
        let mut closed = self.closed.subscribe();
        tokio::select! {
            biased;
            joined = pending => match joined {
                Ok(value) => value,
                // A panic in the work is a rejection of the work: it reaches
                // the caller, as a thrown error would in the TypeScript.
                Err(err) => match err.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    // The runtime is shutting down and dropped the task.
                    Err(_) => late(),
                },
            },
            _ = closed.wait_for(|is_closed| *is_closed) => late(),
        }
    }
}

/// Host-side wrapper around a connector binding, passed to the sandbox in its
/// place so pending calls can be released when the execution settles (see
/// `ExecutionGate`). Forwards to the real binding — a host connector — while
/// the execution is live.
pub struct GatedConnectorBinding {
    binding: Arc<dyn ConnectorTarget>,
    gate: Arc<ExecutionGate>,
}

impl GatedConnectorBinding {
    pub fn new(binding: Arc<dyn ConnectorTarget>, gate: Arc<ExecutionGate>) -> Self {
        GatedConnectorBinding { binding, gate }
    }
}

impl ConnectorTarget for GatedConnectorBinding {
    fn call_tool(
        &self,
        method: String,
        args: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let binding = Arc::clone(&self.binding);
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            gate.run(
                move || binding.call_tool(method, args),
                || {
                    // A value, not an error: it is the control marker.
                    Ok(json!({
                        CONNECTOR_CONTROL_KEY: "error",
                        "message": LATE_CALL_MESSAGE,
                    }))
                },
            )
            .await
        })
    }
}

// ── ToolDispatcher ────────────────────────────────────────────────────

/// Dispatches tool calls from the sandbox back to the host.
// Rust port: the TypeScript is an RpcTarget passed over Workers RPC; here it
// is a plain struct the sandbox host function calls.
pub struct ToolDispatcher {
    fns: IndexMap<String, ToolFn>,
}

impl ToolDispatcher {
    pub fn new(fns: IndexMap<String, ToolFn>) -> Self {
        ToolDispatcher { fns }
    }

    pub async fn call(&self, name: &str, args_json: Option<&str>) -> String {
        let Some(f) = self.fns.get(name) else {
            return stringify_for_codemode(
                &json!({ "error": format!("Tool \"{name}\" not found") }),
            );
        };
        // Rust port: the TypeScript's `try` also covers the parse, so a parse
        // failure is returned as `{ error }`. An empty string counts as absent
        // (`argsJson ? ... : []`). A tool with nothing to return gives `null`
        // where JavaScript's `undefined` would drop the `result` key.
        let outcome = async {
            let args = match args_json {
                Some(json) if !json.is_empty() => parse_for_codemode(json)?,
                _ => Value::Array(vec![]),
            };
            let args = match args {
                Value::Array(items) => items,
                other => vec![other],
            };
            f(args).await
        }
        .await;
        match outcome {
            Ok(result) => stringify_for_codemode(&json!({ "result": result })),
            Err(error) => stringify_for_codemode(&json!({ "error": error })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{BinaryKind, encode_codemode_value};
    use crate::executor_types::tool_fn;
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    mod tool_dispatcher {
        use super::*;

        fn parse(res_json: &str) -> Value {
            serde_json::from_str(res_json).unwrap()
        }

        #[tokio::test]
        async fn should_dispatch_tool_calls_and_return_json_result() {
            let calls: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(vec![]));
            let seen = Arc::clone(&calls);
            let double = tool_fn(move |args| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(args.clone());
                    let n = args[0]["n"].as_i64().unwrap();
                    Ok(json!({ "doubled": n * 2 }))
                }
            });
            let mut fns = IndexMap::new();
            fns.insert("double".to_string(), double);
            let dispatcher = ToolDispatcher::new(fns);

            let res_json = dispatcher
                .call("double", Some(&json!({ "n": 5 }).to_string()))
                .await;
            let data = parse(&res_json);

            assert_eq!(data["result"], json!({ "doubled": 10 }));
            assert_eq!(*calls.lock().unwrap(), vec![vec![json!({ "n": 5 })]]);
        }

        #[tokio::test]
        async fn should_return_error_for_unknown_tool() {
            let dispatcher = ToolDispatcher::new(IndexMap::new());

            let res_json = dispatcher.call("nonexistent", Some("{}")).await;
            let data = parse(&res_json);

            assert!(data["error"].as_str().unwrap().contains("nonexistent"));
            assert_eq!(data["error"], "Tool \"nonexistent\" not found");
        }

        #[tokio::test]
        async fn should_return_error_when_tool_function_throws() {
            let mut fns = IndexMap::new();
            fns.insert(
                "broken".to_string(),
                tool_fn(|_| async { Err("something broke".to_string()) }),
            );
            let dispatcher = ToolDispatcher::new(fns);

            let res_json = dispatcher.call("broken", Some("{}")).await;
            let data = parse(&res_json);

            assert_eq!(data["error"], "something broke");
        }

        #[tokio::test]
        async fn should_dispatch_omitted_args_as_no_arguments() {
            let calls: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(vec![]));
            let seen = Arc::clone(&calls);
            let no_args = tool_fn(move |args| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(args.clone());
                    Ok(Value::Array(args))
                }
            });
            let mut fns = IndexMap::new();
            fns.insert("noArgs".to_string(), no_args);
            let dispatcher = ToolDispatcher::new(fns);

            let res_json = dispatcher.call("noArgs", None).await;
            let data = parse(&res_json);

            assert_eq!(data["result"], json!([]));
            assert_eq!(*calls.lock().unwrap(), vec![Vec::<Value>::new()]);
        }

        #[tokio::test]
        async fn should_preserve_uint8_array_results() {
            let mut fns = IndexMap::new();
            fns.insert(
                "bytes".to_string(),
                tool_fn(|_| async {
                    Ok(encode_codemode_value(BinaryKind::Uint8Array, &[1, 2, 3]))
                }),
            );
            let dispatcher = ToolDispatcher::new(fns);

            let res_json = dispatcher.call("bytes", Some("{}")).await;
            let data = parse(&res_json);

            assert_eq!(
                data["result"],
                json!({ "__codemode_binary_v1__": "Uint8Array", "data": "AQID" })
            );
        }
    }

    // Rust port: extra tests (not in executor.test.ts)

    mod extras {
        use super::*;

        #[tokio::test]
        async fn dispatcher_treats_an_empty_args_string_as_absent_and_spreads_arrays() {
            let mut fns = IndexMap::new();
            fns.insert(
                "echo".to_string(),
                tool_fn(|a| async { Ok(Value::Array(a)) }),
            );
            let dispatcher = ToolDispatcher::new(fns);
            let empty = dispatcher.call("echo", Some("")).await;
            assert_eq!(empty, r#"{"result":[]}"#);
            let spread = dispatcher.call("echo", Some("[1,2]")).await;
            assert_eq!(spread, r#"{"result":[1,2]}"#);
            let single = dispatcher.call("echo", Some("7")).await;
            assert_eq!(single, r#"{"result":[7]}"#);
            let bad = dispatcher.call("echo", Some("{")).await;
            assert!(bad.starts_with(r#"{"error":""#));
        }

        #[tokio::test]
        async fn gate_returns_the_value_of_work_that_finishes_before_close() {
            let gate = ExecutionGate::new();
            let out = gate.run(|| async { 5 }, || 0).await;
            assert_eq!(out, 5);
        }

        #[tokio::test]
        async fn gate_answers_late_when_closed_while_work_is_pending_and_work_still_finishes() {
            let gate = Arc::new(ExecutionGate::new());
            let (release_tx, release_rx) = oneshot::channel::<()>();
            let (done_tx, done_rx) = oneshot::channel::<&'static str>();
            let run = {
                let gate = Arc::clone(&gate);
                tokio::spawn(async move {
                    gate.run(
                        move || async move {
                            let _ = release_rx.await;
                            let _ = done_tx.send("finished");
                            "value"
                        },
                        || "late",
                    )
                    .await
                })
            };
            tokio::task::yield_now().await;
            gate.close();
            assert_eq!(run.await.unwrap(), "late");
            // The work was not cancelled: it runs on once released.
            release_tx.send(()).unwrap();
            assert_eq!(done_rx.await.unwrap(), "finished");
        }

        #[tokio::test]
        async fn gate_answers_late_immediately_after_close() {
            let gate = ExecutionGate::new();
            gate.close();
            gate.close();
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let out = gate
                .run(
                    move || async move {
                        let _ = started_tx.send(());
                        "value"
                    },
                    || "late",
                )
                .await;
            assert_eq!(out, "late");
            // Like the TypeScript, the work still starts.
            started_rx.await.unwrap();
        }

        #[tokio::test]
        async fn gate_drops_a_failure_of_work_that_lost_the_race() {
            let gate = Arc::new(ExecutionGate::new());
            let (release_tx, release_rx) = oneshot::channel::<()>();
            let (done_tx, done_rx) = oneshot::channel::<()>();
            let run = {
                let gate = Arc::clone(&gate);
                tokio::spawn(async move {
                    gate.run(
                        move || async move {
                            let _ = release_rx.await;
                            let _ = done_tx.send(());
                            Err::<(), String>("too late to matter".to_string())
                        },
                        || Err("late".to_string()),
                    )
                    .await
                })
            };
            tokio::task::yield_now().await;
            gate.close();
            assert_eq!(run.await.unwrap(), Err("late".to_string()));
            release_tx.send(()).unwrap();
            done_rx.await.unwrap();
        }

        struct Pong;

        impl ConnectorTarget for Pong {
            fn call_tool(
                &self,
                method: String,
                args: Option<Value>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async move { Ok(json!({ "method": method, "args": args })) })
            }
        }

        #[tokio::test]
        async fn gated_connector_forwards_while_open_and_answers_the_control_error_after_close() {
            let gate = Arc::new(ExecutionGate::new());
            let gated = GatedConnectorBinding::new(Arc::new(Pong), Arc::clone(&gate));
            let open = gated.call_tool("ping".into(), Some(json!(1))).await;
            assert_eq!(open, Ok(json!({ "method": "ping", "args": 1 })));

            gate.close();
            let closed = gated.call_tool("ping".into(), None).await;
            assert_eq!(
                closed,
                Ok(json!({
                    "__codemode_control__": "error",
                    "message": LATE_CALL_MESSAGE,
                }))
            );
        }
    }
}
