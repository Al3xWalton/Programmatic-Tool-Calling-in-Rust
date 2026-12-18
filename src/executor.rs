//! Port of packages/codemode/src/executor.ts (codemode 0.5.9, 4d40001).
//!
//! The host half of the executor (the sandbox codec, `ToolProvider`, the
//! `ExecutionGate`, connector gating and the `ToolDispatcher`) and
//! `DynamicWorkerExecutor`, ported as `QuickJsExecutor`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use rquickjs::function::{Opt, This};
use rquickjs::loader::{BuiltinLoader, BuiltinResolver};
use rquickjs::prelude::Async;
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Constructor, Ctx, Exception, Function,
    Module, Object, Promise, Value as JsValue,
};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use crate::codec::{base64_to_bytes, bytes_to_base64, parse_for_codemode, stringify_for_codemode};
use crate::executor_types::{
    BoxFuture, ConnectorTarget, ExecuteOptions, ExecuteResult, Executor, ResolvedProvider, ToolFn,
    tool_fn,
};
use crate::normalize::normalize_code;
use crate::tool_types::ToolDescriptors;
use crate::utils::sanitize_tool_name;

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
        // even when the gate is already closed. `work` only hands over the
        // future the caller already built: the host function itself was
        // invoked synchronously by the caller, in JavaScript call order.
        // Dropping the join handle detaches the task: a work that loses the
        // race and fails later (returns an `Err`) is dropped without being
        // reported anywhere.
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
        // Rust port: the inner `call_tool` is invoked here, synchronously, not
        // inside the async block: Workers RPC runs the host function's
        // synchronous prefix in JavaScript call order, and the durable
        // runtime's replay numbering depends on that order.
        let call = self.binding.call_tool(method, args);
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            gate.run(
                move || call,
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

    // Rust port: a plain `fn` returning a future, so the lookup, the argument
    // parse and the call to the tool function (its synchronous body, up to
    // the first `await`) all happen when `call` is invoked, in JavaScript call
    // order, as over Workers RPC. Only the awaiting of the tool's future is
    // deferred.
    pub fn call(
        &self,
        name: &str,
        args_json: Option<&str>,
    ) -> impl std::future::Future<Output = String> + Send + 'static + use<> {
        // Rust port: the TypeScript's `try` also covers the parse, so a parse
        // failure is returned as `{ error }`. An empty string counts as absent
        // (`argsJson ? ... : []`). A tool with nothing to return gives `null`
        // where JavaScript's `undefined` would drop the `result` key. A tool
        // that is not found is `{ error }` too, so it is carried as an `Err`.
        let started: Result<BoxFuture<'static, Result<Value, String>>, String> =
            match self.fns.get(name) {
                None => Err(format!("Tool \"{name}\" not found")),
                Some(f) => {
                    let parsed = match args_json {
                        Some(json) if !json.is_empty() => parse_for_codemode(json),
                        _ => Ok(Value::Array(vec![])),
                    };
                    parsed.map(|args| {
                        let args = match args {
                            Value::Array(items) => items,
                            other => vec![other],
                        };
                        f(args)
                    })
                }
            };
        async move {
            let outcome = match started {
                Ok(pending) => pending.await,
                Err(error) => Err(error),
            };
            match outcome {
                Ok(result) => stringify_for_codemode(&json!({ "result": result })),
                Err(error) => stringify_for_codemode(&json!({ "error": error })),
            }
        }
    }
}

// ── DynamicWorkerExecutor ─────────────────────────────────────────────

// Rust port: `DynamicWorkerExecutor` and `DynamicWorkerExecutorOptions`
// become `QuickJsExecutor` and `QuickJsExecutorOptions`. The Worker isolate a
// Dynamic Worker runs in is a fresh embedded QuickJS runtime here, with the
// same generated harness, so scripts behave as they do in Code Mode.
const DEFAULT_DYNAMIC_WORKER_EXECUTION_TIMEOUT_MS: u64 = 60_000;

// Rust port: a Worker isolate's memory limit is 128 MiB; the QuickJS runtime
// gets the same.
const MEMORY_LIMIT: usize = 128 * 1024 * 1024;

// Rust port: how long past `timeout` a script may keep running CPU-bound
// before the interrupt handler stops it (see `QuickJsExecutor`).
const INTERRUPT_GRACE: Duration = Duration::from_secs(1);

// Rust port: the module that `import { WorkerEntrypoint } from
// "cloudflare:workers"` resolves to. Only the part the harness uses.
const WORKERS_MODULE: &str =
    "export class WorkerEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }";

// Rust port: `setTimeout` and `clearTimeout`, which QuickJS lacks and Workers
// has. `sleep` is a host function that resolves after the delay on the
// thread's Tokio runtime; this wraps it in the Workers API (an id back, extra
// arguments passed on, a cleared timer never calls `fn`). It takes `sleep` as
// an argument so that it never becomes a global the script can see.
const TIMERS: &str = r#"
(sleep) => {
  let nextId = 0;
  const pending = new Set();
  globalThis.setTimeout = (fn, ms, ...args) => {
    const id = ++nextId;
    pending.add(id);
    sleep(Math.max(0, Number(ms) || 0)).then(() => { if (pending.delete(id)) fn(...args); });
    return id;
  };
  globalThis.clearTimeout = (id) => { pending.delete(id); };
}
"#;

// Rust port: `structuredClone`, which QuickJS lacks and Workers has (Code
// Mode's own OpenAPI sandbox code calls it). It follows the HTML structured
// clone algorithm for the values a script can make here: primitives, plain
// objects (own enumerable string keys), arrays, Date, RegExp, Map, Set,
// ArrayBuffer, typed arrays, DataView, Error objects and the Boolean, Number,
// String and BigInt wrappers. Shared and circular references are kept, and
// prototypes are not (a class instance comes back as a plain object).
// Anything else throws a `DataCloneError`, worded as Node and V8 word it:
// `<String(value)> could not be cloned.`, with `#<ConstructorName>` standing
// for an object. There is no `DOMException` to use, so the error is an `Error`
// with `name` "DataCloneError" and `code` 25 (`DOMException.DATA_CLONE_ERR`).
// The `options` argument (`transfer`) is ignored. Like `TIMERS` it is a
// function that sets the global, so that its helpers never become globals.
const STRUCTURED_CLONE: &str = r##"
() => {
  const toTag = (v) => Object.prototype.toString.call(v).slice(8, -1);
  const hasOwn = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
  const typedArrays = {};
  for (const name of [
    "Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array",
    "Int32Array", "Uint32Array", "Float16Array", "Float32Array", "Float64Array",
    "BigInt64Array", "BigUint64Array",
  ]) {
    if (typeof globalThis[name] === "function") typedArrays[name] = globalThis[name];
  }
  const errors = {
    Error, EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError,
  };
  const uncloneable = new Set([
    "WeakMap", "WeakSet", "WeakRef", "Promise", "FinalizationRegistry",
    "Generator", "AsyncGenerator", "Symbol",
  ]);
  const fail = (what) => {
    const error = new Error(what + " could not be cloned.");
    error.name = "DataCloneError";
    error.code = 25;
    return error;
  };
  const describe = (v) => {
    if (typeof v === "function") return Function.prototype.toString.call(v);
    if (typeof v === "symbol") return String(v);
    if (typeof v === "object" && v !== null) {
      const ctor = v.constructor;
      return "#<" + (typeof ctor === "function" && ctor.name ? ctor.name : "Object") + ">";
    }
    return String(v);
  };
  const define = (o, k, value) =>
    Object.defineProperty(o, k, { value, writable: true, configurable: true, enumerable: false });
  const copyKeys = (from, to, seen) => {
    for (const key of Object.keys(from)) to[key] = clone(from[key], seen);
  };
  const clone = (v, seen) => {
    if (typeof v === "function" || typeof v === "symbol") throw fail(describe(v));
    if (typeof v !== "object" || v === null) return v;
    if (seen.has(v)) return seen.get(v);
    const tag = toTag(v);
    let out;
    if (Array.isArray(v)) {
      out = new Array(v.length);
      seen.set(v, out);
      copyKeys(v, out, seen);
    } else if (tag === "Date") {
      out = new Date(Date.prototype.getTime.call(v));
      seen.set(v, out);
    } else if (tag === "RegExp") {
      out = new RegExp(v.source, v.flags);
      seen.set(v, out);
    } else if (tag === "Map") {
      out = new Map();
      seen.set(v, out);
      const entries = [];
      Map.prototype.forEach.call(v, (value, key) => entries.push([key, value]));
      for (const [key, value] of entries) out.set(clone(key, seen), clone(value, seen));
    } else if (tag === "Set") {
      out = new Set();
      seen.set(v, out);
      const values = [];
      Set.prototype.forEach.call(v, (value) => values.push(value));
      for (const value of values) out.add(clone(value, seen));
    } else if (tag === "ArrayBuffer") {
      out = ArrayBuffer.prototype.slice.call(v, 0);
      seen.set(v, out);
    } else if (tag === "DataView") {
      const buffer = clone(v.buffer, seen);
      out = new DataView(buffer, v.byteOffset, v.byteLength);
      seen.set(v, out);
    } else if (hasOwn(typedArrays, tag) && ArrayBuffer.isView(v)) {
      const buffer = clone(v.buffer, seen);
      out = new typedArrays[tag](buffer, v.byteOffset, v.length);
      seen.set(v, out);
    } else if (tag === "Error") {
      const Ctor = hasOwn(errors, v.name) && v instanceof errors[v.name] ? errors[v.name] : Error;
      out = new Ctor();
      seen.set(v, out);
      if (hasOwn(v, "message")) define(out, "message", String(v.message));
      if (typeof v.stack === "string") define(out, "stack", v.stack);
      if (hasOwn(v, "cause")) define(out, "cause", clone(v.cause, seen));
    } else if (tag === "Number") {
      out = Object(Number.prototype.valueOf.call(v));
      seen.set(v, out);
    } else if (tag === "String") {
      out = Object(String.prototype.valueOf.call(v));
      seen.set(v, out);
    } else if (tag === "Boolean") {
      out = Object(Boolean.prototype.valueOf.call(v));
      seen.set(v, out);
    } else if (tag === "BigInt") {
      out = Object(BigInt.prototype.valueOf.call(v));
      seen.set(v, out);
    } else if (uncloneable.has(tag)) {
      throw fail(describe(v));
    } else {
      out = {};
      seen.set(v, out);
      copyKeys(v, out, seen);
    }
    return out;
  };
  globalThis.structuredClone = function structuredClone(value) {
    if (arguments.length === 0) {
      throw new TypeError("structuredClone requires at least 1 argument, but only 0 were passed");
    }
    return clone(value, new Map());
  };
}
"##;

// Rust port: the sandbox codec's own `__stringifyForCodemode` and
// `__parseForCodemode`, without making them globals. They carry values between
// the host and the sandbox: binary values travel as codec envelopes.
// `stringifyResult` carries the final result only: it also encodes a BigInt as
// the storage codec's BigInt envelope, because Workers RPC structured-clones a
// BigInt to the host intact, where `JSON.stringify` would throw. Tool-call
// arguments keep `stringify`, which throws on a BigInt as Code Mode's does.
const CODEC_FUNCTIONS: &str = r#"
    const __CODEMODE_BIGINT_TAG = "__codemode_bigint_v1__";
    function __stringifyResult(value) {
      return JSON.stringify(value, (_key, nested) =>
        typeof nested === "bigint"
          ? { [__CODEMODE_BIGINT_TAG]: nested.toString() }
          : __encodeCodemodeValue(nested));
    }
    return { stringify: __stringifyForCodemode, parse: __parseForCodemode, stringifyResult: __stringifyResult };
"#;

// Rust port: the Rust side of `DynamicWorkerExecutorOptions`. `loader`
// (the Worker Loader binding) has no counterpart: the sandbox is an embedded
// QuickJS runtime. `globalOutbound` has none either: its default, `null`, is
// what ptc always does, so the sandbox has no `fetch` or `connect` at all.
// `bindings` (extra env bindings) has none: there is no Worker `env`; the
// connectors passed to `execute` reach the sandbox directly.
#[derive(Debug, Clone, Default)]
pub struct QuickJsExecutorOptions {
    /// Timeout in milliseconds for code execution. Defaults to 60000 (60s).
    pub timeout: Option<u64>,
    /// Memory limit for the QuickJS heap, in bytes. `None` means 128 MiB, the
    /// size of a Worker isolate.
    ///
    /// Rust-side addition: Code Mode has no such option (a Worker's limit is
    /// fixed). A script that goes over the limit fails with an out-of-memory
    /// error. For hosts with little memory, such as a phone.
    pub memory_limit: Option<usize>,
    /// Additional modules to make available in the sandbox.
    /// Keys are module specifiers (e.g. `"mylib.js"`), values are module source code.
    ///
    /// Note: the key `"executor.js"` is reserved and will be ignored if provided.
    pub modules: IndexMap<String, String>,
}

/// Executes code in an isolated QuickJS runtime.
/// Tool calls are dispatched through host functions: the host passes
/// ToolDispatchers (one per namespace) to the harness's evaluate() method.
///
/// The sandbox has no `fetch` or `connect`, nor any file, process or network
/// access: it can only call the tools and connectors it is given.
///
/// ```text
/// let result = executor.execute(code, vec![
///     ResolvedProvider { name: "codemode", fns: { search: searchFn }, .. },
///     ResolvedProvider { name: "state", fns: { readFile: readFileFn }, .. },
/// ], None).await;
/// // sandbox has both codemode.search() and state.readFile()
/// ```
pub struct QuickJsExecutor {
    timeout: u64,
    memory_limit: usize,
    modules: IndexMap<String, String>,
}

impl QuickJsExecutor {
    pub fn new(options: QuickJsExecutorOptions) -> Self {
        let timeout = options
            .timeout
            .unwrap_or(DEFAULT_DYNAMIC_WORKER_EXECUTION_TIMEOUT_MS);
        // `const { "executor.js": _, ...safeModules } = options.modules ?? {}`
        let mut modules = options.modules;
        modules.shift_remove("executor.js");
        let memory_limit = options.memory_limit.unwrap_or(MEMORY_LIMIT);
        QuickJsExecutor {
            timeout,
            memory_limit,
            modules,
        }
    }
}

/// An `ExecuteResult` that carries only an error.
fn failure(error: impl Into<String>) -> ExecuteResult {
    ExecuteResult {
        result: None,
        error: Some(error.into()),
        logs: None,
    }
}

// Rust port: what the sandbox thread needs, gathered so it can move there.
struct SandboxJob {
    executor_module: String,
    modules: IndexMap<String, String>,
    dispatchers: IndexMap<String, Arc<ToolDispatcher>>,
    connectors: IndexMap<String, Arc<GatedConnectorBinding>>,
    handle: Handle,
    gate: Arc<ExecutionGate>,
    timeout: u64,
    memory_limit: usize,
}

impl Executor for QuickJsExecutor {
    fn execute<'a>(
        &'a self,
        code: &'a str,
        providers: Vec<ResolvedProvider>,
        options: Option<ExecuteOptions>,
    ) -> BoxFuture<'a, ExecuteResult> {
        Box::pin(self.execute_inner(code, providers, options))
    }
}

impl QuickJsExecutor {
    async fn execute_inner(
        &self,
        code: &str,
        providers: Vec<ResolvedProvider>,
        options: Option<ExecuteOptions>,
    ) -> ExecuteResult {
        // Rust port: the TypeScript's deprecated `execute(code, fns)` form is
        // left out (see `Executor`).
        let normalized = normalize_code(code);
        let timeout_ms = self.timeout;

        // Validate provider names. Each provider is declared as a top-level
        // `const <name>` inside the generated `evaluate()` body, so a provider
        // name must not collide with the harness's own locals/imports or with the
        // JS globals the harness relies on (e.g. `Promise.race`, `setTimeout`,
        // `new Error`, `console`) — shadowing those would break execution in
        // confusing ways.
        const RESERVED_NAMES: &[&str] = &[
            // Harness internals (locals/imports/classes in the generated module).
            "__dispatchers",
            "__connectors",
            "__logs",
            "__CODEMODE_BINARY_TAG",
            "__bytesToBase64",
            "__base64ToBytes",
            "__encodeCodemodeValue",
            "__decodeCodemodeValue",
            "__stringifyForCodemode",
            "__parseForCodemode",
            "WorkerEntrypoint",
            "CodeExecutor",
            // Globals the generated harness code depends on.
            "Promise",
            "setTimeout",
            "Error",
            "String",
            "console",
            "Object",
            "Proxy",
            "JSON",
            "Math",
            "Uint8Array",
            "ArrayBuffer",
            "btoa",
            "atob",
        ];
        // `/^[a-zA-Z_$][a-zA-Z0-9_$]*$/`
        let valid_ident = |name: &str| {
            let mut chars = name.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        };
        let mut seen_names: HashSet<&str> = HashSet::new();
        for provider in &providers {
            if RESERVED_NAMES.contains(&provider.name.as_str()) {
                return failure(format!("Provider name \"{}\" is reserved", provider.name));
            }
            if !valid_ident(&provider.name) {
                return failure(format!(
                    "Provider name \"{}\" is not a valid JavaScript identifier",
                    provider.name
                ));
            }
            if seen_names.contains(provider.name.as_str()) {
                return failure(format!("Duplicate provider name \"{}\"", provider.name));
            }
            seen_names.insert(&provider.name);
        }

        // Connector bindings — passed to the sandbox's evaluate().
        // These use direct calls (callTool) instead of ToolDispatcher serialization.
        let connectors = options.map(|o| o.connectors).unwrap_or_default();
        let connector_names: HashSet<&str> = connectors.iter().map(|c| c.name.as_str()).collect();

        // Validate connector names don't clash with provider names or reserved
        // names. RESERVED_NAMES includes the `evaluate(__dispatchers, __connectors)`
        // parameters, so a connector/provider can't shadow the RPC bindings its own
        // generated proxy reads from (`__connectors.<name>.callTool(...)`).
        for connector in &connectors {
            if RESERVED_NAMES.contains(&connector.name.as_str()) {
                return failure(format!("Connector name \"{}\" is reserved", connector.name));
            }
            if !valid_ident(&connector.name) {
                return failure(format!(
                    "Connector name \"{}\" is not a valid JavaScript identifier",
                    connector.name
                ));
            }
            if seen_names.contains(connector.name.as_str()) {
                return failure(format!(
                    "Duplicate name \"{}\" (connector clashes with provider)",
                    connector.name
                ));
            }
            seen_names.insert(&connector.name);
        }

        // Generate Proxy globals for dispatcher-backed providers.
        // Backed by a real object so a provider's `prelude` can assign real
        // in-sandbox functions (own properties) that take precedence over dispatch.
        let proxy_inits: Vec<String> = providers
            .iter()
            .filter(|p| !connector_names.contains(p.name.as_str()))
            .map(|p| {
                let name = &p.name;
                [
                    format!("    const {name} = new Proxy({{}}, {{"),
                    "      get: (target, toolName) => {".to_string(),
                    "        if (Object.prototype.hasOwnProperty.call(target, toolName)) return target[toolName];".to_string(),
                    "        if (typeof toolName !== \"string\") return undefined;".to_string(),
                    "        return async (...args) => {".to_string(),
                    format!("          const resJson = await __dispatchers.{name}.call(String(toolName), __stringifyForCodemode(args));"),
                    "          const data = __parseForCodemode(resJson);".to_string(),
                    "          if (data.error) throw new Error(data.error);".to_string(),
                    "          return data.result;".to_string(),
                    "        };".to_string(),
                    "      }".to_string(),
                    "    });".to_string(),
                ]
                .join("\n")
            })
            .collect();

        // Sandbox-side preludes (e.g. codemode.step) injected after proxy setup.
        let prelude_inits: Vec<String> = providers
            .iter()
            // `p.prelude` truthiness: an empty prelude is skipped.
            .filter(|p| !connector_names.contains(p.name.as_str()))
            .filter_map(|p| p.prelude.clone().filter(|prelude| !prelude.is_empty()))
            .collect();

        // Generate Proxy globals for connector-backed namespaces.
        // These call connector.callTool(method, args) through a host function —
        // no serialization layer. Connector bindings are passed as an argument to
        // evaluate() (not via env).
        //
        // A binding never throws across the boundary (that would leave an
        // unhandled remote rejection); instead it returns a control marker —
        // "pause" (awaiting approval) or "error" (the host call threw) — which we
        // turn into a local throw here, where the sandbox's own try/catch
        // handles it.
        let connector_proxy_inits: Vec<String> = connectors
            .iter()
            .map(|c| {
                let name = &c.name;
                [
                    format!("    const {name} = new Proxy({{}}, {{"),
                    "      get: (_, toolName) => {".to_string(),
                    "        if (typeof toolName !== \"string\") return undefined;".to_string(),
                    "        return async (...args) => {".to_string(),
                    format!("          const __r = await __connectors.{name}.callTool(toolName, args[0]);"),
                    "          if (__r && typeof __r === \"object\") {".to_string(),
                    format!("            if (__r.{CONNECTOR_CONTROL_KEY} === \"pause\") throw new Error(\"{PAUSE_SENTINEL_LITERAL}\");"),
                    format!("            if (__r.{CONNECTOR_CONTROL_KEY} === \"error\") throw new Error(String(__r.message));"),
                    "          }".to_string(),
                    "          return __r;".to_string(),
                    "        };".to_string(),
                    "      }".to_string(),
                    "    });".to_string(),
                ]
                .join("\n")
            })
            .collect();

        let mut executor_module_lines: Vec<String> = vec![
            "import { WorkerEntrypoint } from \"cloudflare:workers\";".to_string(),
            "".to_string(),
            "export default class CodeExecutor extends WorkerEntrypoint {".to_string(),
            "  async evaluate(__dispatchers = {}, __connectors = {}) {".to_string(),
            "    const __logs = [];".to_string(),
            "    console.log = (...a) => { __logs.push(a.map(String).join(\" \")); };".to_string(),
            "    console.warn = (...a) => { __logs.push(\"[warn] \" + a.map(String).join(\" \")); };".to_string(),
            "    console.error = (...a) => { __logs.push(\"[error] \" + a.map(String).join(\" \")); };".to_string(),
            SANDBOX_CODEC.to_string(),
        ];
        executor_module_lines.extend(proxy_inits);
        executor_module_lines.extend(connector_proxy_inits);
        executor_module_lines.extend(prelude_inits);
        executor_module_lines.extend([
            "".to_string(),
            "    try {".to_string(),
            "      const result = await Promise.race([".to_string(),
            "        (".to_string(),
            normalized,
            ")(),".to_string(),
            format!(
                "        new Promise((_, reject) => setTimeout(() => reject(new Error(\"Execution timed out\")), {timeout_ms}))"
            ),
            "      ]);".to_string(),
            "      return { result, logs: __logs };".to_string(),
            "    } catch (err) {".to_string(),
            "      return { result: undefined, error: err instanceof Error ? err.message : String(err), logs: __logs };".to_string(),
            "    }".to_string(),
            "  }".to_string(),
            "}".to_string(),
        ]);
        let executor_module = executor_module_lines.join("\n");

        // Build dispatcher map: { codemode: ToolDispatcher, state: ToolDispatcher, ... }
        // Sanitize fn keys so raw tool names (e.g. "github.list-issues") become
        // valid JS identifiers (e.g. "github_list_issues") on the proxy.
        let gate = Arc::new(ExecutionGate::new());
        let mut dispatchers: IndexMap<String, Arc<ToolDispatcher>> = IndexMap::new();
        for provider in &providers {
            let mut sanitized_fns: IndexMap<String, ToolFn> = IndexMap::new();
            let mut sanitized_names: HashMap<String, &str> = HashMap::new();
            for (name, f) in &provider.fns {
                let sanitized_name = sanitize_tool_name(name);
                if let Some(existing_name) = sanitized_names.get(&sanitized_name)
                    && *existing_name != name.as_str()
                {
                    return failure(format!(
                        "Tool names \"{existing_name}\" and \"{name}\" both sanitize to \
                         \"{sanitized_name}\" in provider \"{}\"",
                        provider.name
                    ));
                }
                sanitized_names.insert(sanitized_name.clone(), name);
                // Gated: a call still pending when the execution settles is answered
                // with an error instead of holding the sandbox open (see ExecutionGate).
                let gated: ToolFn = {
                    let gate = Arc::clone(&gate);
                    let f = Arc::clone(f);
                    tool_fn(move |args| {
                        // Rust port: `f` is invoked here, synchronously, so
                        // its synchronous body runs in JavaScript call order
                        // (see `ToolDispatcher::call`).
                        let call = f(args);
                        let gate = Arc::clone(&gate);
                        async move {
                            gate.run(move || call, || Err(LATE_CALL_MESSAGE.to_string()))
                                .await
                        }
                    })
                };
                sanitized_fns.insert(sanitized_name, gated);
            }
            dispatchers.insert(
                provider.name.clone(),
                Arc::new(ToolDispatcher::new(sanitized_fns)),
            );
        }

        // Connector bindings are passed as an evaluate() argument. Each is
        // wrapped so a call still pending when the execution settles is released
        // (see ExecutionGate).
        let mut connector_bindings: IndexMap<String, Arc<GatedConnectorBinding>> = IndexMap::new();
        for connector in &connectors {
            connector_bindings.insert(
                connector.name.clone(),
                Arc::new(GatedConnectorBinding::new(
                    Arc::clone(&connector.binding),
                    Arc::clone(&gate),
                )),
            );
        }

        // Rust port: the Worker Loader's `load()` becomes a fresh QuickJS
        // runtime on its own OS thread (rquickjs's runtime is not `Send`). Its
        // tool and connector calls are `Send` futures spawned on this caller's
        // Tokio runtime.
        let Ok(handle) = Handle::try_current() else {
            return failure("The sandbox needs a Tokio runtime to call tools on");
        };
        let job = SandboxJob {
            executor_module,
            modules: self.modules.clone(),
            dispatchers,
            connectors: connector_bindings,
            handle,
            gate: Arc::clone(&gate),
            timeout: timeout_ms,
            memory_limit: self.memory_limit,
        };
        let (tx, rx) = oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("ptc-js".into())
            .spawn(move || {
                let _ = tx.send(run_sandbox(job));
            });
        if let Err(err) = spawned {
            gate.close();
            return failure(format!("Could not start the sandbox thread: {err}"));
        }
        // The thread closes the gate when `evaluate` settles; if it died
        // instead, close it here, so that no call stays pending.
        let outcome = rx.await;
        gate.close();
        outcome.unwrap_or_else(|_| failure("The sandbox thread stopped unexpectedly"))
    }
}

/// Runs the job on the current (sandbox) thread with a current-thread Tokio
/// runtime for timers.
fn run_sandbox(job: SandboxJob) -> ExecuteResult {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return failure(format!("Could not start the sandbox runtime: {err}")),
    };
    runtime.block_on(sandbox(job))
}

async fn sandbox(job: SandboxJob) -> ExecuteResult {
    let SandboxJob {
        executor_module,
        modules,
        dispatchers,
        connectors,
        handle,
        gate,
        timeout,
        memory_limit,
    } = job;
    // Rust port: Workers stops a CPU-bound script with the isolate's CPU
    // limit; the harness's own `setTimeout` race can't, as a tight loop never
    // lets a timer run. This interrupt handler is the backstop: once the
    // deadline (timeout plus a second of grace) passes, the script is stopped
    // and the run answers with the harness's own timeout message, and no logs
    // (the harness never got to return them).
    let interrupted = Arc::new(AtomicBool::new(false));
    let timed_out = || ExecuteResult {
        result: None,
        error: Some("Execution timed out".to_string()),
        logs: None,
    };

    let rt = match AsyncRuntime::new() {
        Ok(rt) => rt,
        Err(err) => return failure(format!("Could not start the QuickJS runtime: {err}")),
    };
    rt.set_memory_limit(memory_limit).await;
    let deadline = Instant::now() + Duration::from_millis(timeout) + INTERRUPT_GRACE;
    {
        let interrupted = Arc::clone(&interrupted);
        rt.set_interrupt_handler(Some(Box::new(move || {
            if Instant::now() > deadline {
                interrupted.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        })))
        .await;
    }
    // The modules the sandbox can import: the `cloudflare:workers` stub, the
    // harness, and the caller's own.
    let mut resolver = BuiltinResolver::default()
        .with_module("cloudflare:workers")
        .with_module("executor.js");
    let mut loader = BuiltinLoader::default()
        .with_module("cloudflare:workers", WORKERS_MODULE)
        .with_module("executor.js", executor_module);
    for (name, source) in modules {
        resolver.add_module(name.clone());
        loader.add_module(name, source);
    }
    rt.set_loader(resolver, loader).await;
    let context = match AsyncContext::full(&rt).await {
        Ok(context) => context,
        Err(err) => return failure(format!("Could not start the QuickJS context: {err}")),
    };

    let outcome = context
        .async_with(async move |ctx| evaluate_in(&ctx, dispatchers, connectors, handle).await)
        .await;
    // The execution is over: release any tool call the code left pending so
    // it can't keep waiting on the host.
    gate.close();
    // Dropping the context and runtime ends the sandbox.
    drop(context);
    drop(rt);

    match outcome {
        _ if interrupted.load(Ordering::Relaxed) => timed_out(),
        Ok(Ok(result)) => result,
        Ok(Err(message)) => failure(message),
        Err(err) => failure(format!("The sandbox stopped: {err}")),
    }
}

/// A caught JavaScript exception as text: its message, as `err.message` is.
fn caught_message(err: CaughtError<'_>) -> String {
    match err {
        CaughtError::Exception(exception) => {
            exception.message().unwrap_or_else(|| exception.to_string())
        }
        other => other.to_string(),
    }
}

/// Sets up the globals Workers has and QuickJS lacks, builds the dispatchers
/// and connectors, loads the harness and runs `evaluate`.
async fn evaluate_in<'js>(
    ctx: &Ctx<'js>,
    dispatchers: IndexMap<String, Arc<ToolDispatcher>>,
    connectors: IndexMap<String, Arc<GatedConnectorBinding>>,
    handle: Handle,
) -> Result<ExecuteResult, String> {
    let setup = |err: rquickjs::Error| format!("Could not set up the sandbox: {err}");
    install_globals(ctx)?;

    let codec: Object = ctx
        .eval(format!(
            "(() => {{ {SANDBOX_CODEC}\n{CODEC_FUNCTIONS} }})()"
        ))
        .catch(ctx)
        .map_err(caught_message)?;
    let stringify: Function = codec.get("stringify").map_err(setup)?;
    let parse: Function = codec.get("parse").map_err(setup)?;
    let stringify_result: Function = codec.get("stringifyResult").map_err(setup)?;

    // `__dispatchers`: one `{ call(name, argsJson) }` per provider.
    let dispatcher_objects = Object::new(ctx.clone()).map_err(setup)?;
    for (name, dispatcher) in dispatchers {
        let namespace = Object::new(ctx.clone()).map_err(setup)?;
        let handle = handle.clone();
        // Rust port: the host functions take `Ctx` as a parameter rather than
        // capturing one: a `Ctx` held by a closure that a global can reach is
        // a reference cycle QuickJS can't see, and the runtime then can't be
        // freed.
        let call = Function::new(
            ctx.clone(),
            Async(
                move |thrower: Ctx<'js>, tool_name: String, args_json: Opt<String>| {
                    let handle = handle.clone();
                    // Rust port: the call is made here, in the closure's
                    // synchronous prefix, which rquickjs runs when
                    // JavaScript calls the function. The tool function's
                    // synchronous body therefore starts in JavaScript call
                    // order, as it does over Workers RPC; the durable
                    // runtime numbers calls by that order. Only the future
                    // is spawned.
                    let pending = dispatcher.call(&tool_name, args_json.0.as_deref());
                    async move {
                        let joined = handle.spawn(pending).await;
                        joined.map_err(|err| {
                            Exception::throw_message(
                                &thrower,
                                &format!("The tool call failed: {err}"),
                            )
                        })
                    }
                },
            ),
        )
        .map_err(setup)?;
        namespace.set("call", call).map_err(setup)?;
        dispatcher_objects.set(name, namespace).map_err(setup)?;
    }

    // `__connectors`: one `{ callTool(method, args) }` per connector.
    let connector_objects = Object::new(ctx.clone()).map_err(setup)?;
    for (name, binding) in connectors {
        let namespace = Object::new(ctx.clone()).map_err(setup)?;
        let handle = handle.clone();
        let stringify = stringify.clone();
        let parse = parse.clone();
        let call_tool = Function::new(
            ctx.clone(),
            Async(
                move |thrower: Ctx<'js>, method: String, args: Opt<JsValue<'js>>| {
                    let binding = Arc::clone(&binding);
                    let handle = handle.clone();
                    let parse = parse.clone();
                    // `args` as JSON (`undefined` stays `None`), made right away
                    // while the JavaScript value is at hand.
                    let args_json: Result<Option<Value>, String> = match args.0 {
                        None => Ok(None),
                        Some(value) => stringify
                            .call::<_, Option<String>>((value,))
                            .catch(&thrower)
                            .map_err(caught_message)
                            .and_then(|json| match json {
                                None => Ok(None),
                                Some(json) => serde_json::from_str(&json)
                                    .map(Some)
                                    .map_err(|err| err.to_string()),
                            }),
                    };
                    // Rust port: as for the dispatchers above, the binding is
                    // called here, synchronously, so the connector's
                    // synchronous body starts in JavaScript call order (what
                    // replay numbering in the durable runtime depends on,
                    // and what Workers RPC gives). Only the future is
                    // spawned.
                    let pending = args_json.map(|args| binding.call_tool(method, args));
                    async move {
                        let pending = pending
                            .map_err(|message| Exception::throw_message(&thrower, &message))?;
                        let answer = handle
                            .spawn(pending)
                            .await
                            .map_err(|err| {
                                Exception::throw_message(
                                    &thrower,
                                    &format!("The connector call failed: {err}"),
                                )
                            })?
                            .map_err(|message| Exception::throw_message(&thrower, &message))?;
                        parse
                            .call::<_, JsValue>((answer.to_string(),))
                            .catch(&thrower)
                            .map_err(|err| Exception::throw_message(&thrower, &caught_message(err)))
                    }
                },
            ),
        )
        .map_err(setup)?;
        namespace.set("callTool", call_tool).map_err(setup)?;
        connector_objects.set(name, namespace).map_err(setup)?;
    }

    // Import the harness, build `new CodeExecutor()` and call `evaluate`.
    let exports: Object = Module::import(ctx, "executor.js")
        .catch(ctx)
        .map_err(caught_message)?
        .into_future::<Object>()
        .await
        .catch(ctx)
        .map_err(caught_message)?;
    let code_executor: Constructor = exports.get("default").map_err(setup)?;
    let instance: Object = code_executor
        .construct(())
        .catch(ctx)
        .map_err(caught_message)?;
    let evaluate: Function = instance.get("evaluate").map_err(setup)?;
    let response: Object = evaluate
        .call::<_, Promise>((This(instance), dispatcher_objects, connector_objects))
        .catch(ctx)
        .map_err(caught_message)?
        .into_future::<Object>()
        .await
        .catch(ctx)
        .map_err(caught_message)?;

    let error: Option<String> = response.get("error").map_err(setup)?;
    let logs: Option<Vec<String>> = response.get("logs").map_err(setup)?;
    // `if (response.error)`: an empty error message counts as none.
    if let Some(error) = error.filter(|e| !e.is_empty()) {
        return Ok(ExecuteResult {
            result: None,
            error: Some(error),
            logs,
        });
    }
    // Rust port: Workers RPC structured-clones the result back to the host;
    // here it travels as JSON, so a value JSON can't hold comes back as JSON
    // would print it (`NaN` as `null`, a function dropped). Binary values are
    // encoded as codec envelopes, as `SANDBOX_CODEC` does for tool calls, and
    // a BigInt as the storage codec's BigInt envelope (see `CODEC_FUNCTIONS`).
    let result: JsValue = response.get("result").map_err(setup)?;
    let result = match stringify_result
        .call::<_, Option<String>>((result,))
        .catch(ctx)
    {
        Ok(None) => None,
        Ok(Some(json)) => Some(serde_json::from_str(&json).map_err(|err| err.to_string())?),
        Err(err) => {
            return Ok(ExecuteResult {
                result: None,
                error: Some(caught_message(err)),
                logs,
            });
        }
    };
    Ok(ExecuteResult {
        result,
        error: None,
        logs,
    })
}

/// Defines `console`, `setTimeout`, `clearTimeout`, `structuredClone`, `btoa` and `atob`:
/// globals Workers has and QuickJS lacks.
fn install_globals<'js>(ctx: &Ctx<'js>) -> Result<(), String> {
    let setup = |err: rquickjs::Error| format!("Could not set up the sandbox: {err}");
    let globals = ctx.globals();
    // The harness assigns `log`, `warn` and `error`.
    globals
        .set("console", Object::new(ctx.clone()).map_err(setup)?)
        .map_err(setup)?;

    let sleep = Function::new(
        ctx.clone(),
        Async(|ms: f64| async move {
            // Browsers cap a delay at 2^31 - 1 ms.
            let ms = ms.clamp(0.0, 2_147_483_647.0);
            tokio::time::sleep(Duration::from_secs_f64(ms / 1000.0)).await;
        }),
    )
    .map_err(setup)?;
    let timers: Function = ctx.eval(TIMERS).catch(ctx).map_err(caught_message)?;
    timers
        .call::<_, ()>((sleep,))
        .catch(ctx)
        .map_err(caught_message)?;

    let structured_clone: Function = ctx
        .eval(STRUCTURED_CLONE)
        .catch(ctx)
        .map_err(caught_message)?;
    structured_clone
        .call::<_, ()>(())
        .catch(ctx)
        .map_err(caught_message)?;

    // Rust port: the error texts are the DOMException messages browsers give.
    let btoa = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, data: String| -> rquickjs::Result<String> {
            let mut bytes = Vec::with_capacity(data.len());
            for c in data.chars() {
                match u8::try_from(u32::from(c)) {
                    Ok(byte) => bytes.push(byte),
                    Err(_) => {
                        return Err(Exception::throw_dom(
                            &ctx,
                            "InvalidCharacterError",
                            "The string to be encoded contains characters outside of the Latin1 range.",
                        ));
                    }
                }
            }
            Ok(bytes_to_base64(&bytes))
        },
    )
    .map_err(setup)?;
    globals.set("btoa", btoa).map_err(setup)?;
    let atob = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, data: String| -> rquickjs::Result<String> {
            match base64_to_bytes(&data) {
                // Each byte is one character of a binary string.
                Ok(bytes) => Ok(bytes.into_iter().map(char::from).collect()),
                Err(message) => Err(Exception::throw_dom(
                    &ctx,
                    "InvalidCharacterError",
                    &message,
                )),
            }
        },
    )
    .map_err(setup)?;
    globals.set("atob", atob).map_err(setup)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{BinaryKind, encode_codemode_value};
    use crate::executor_types::{ConnectorBinding, tool_fn};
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

    // ── DynamicWorkerExecutor tests ───────────────────────────────────

    // Rust port: helpers standing in for the TypeScript test file's
    // `codemodeProvider` and `vi.fn`.

    use crate::codec::{Binary, decode_codemode_value};

    type Calls = Arc<Mutex<Vec<Vec<Value>>>>;

    /// Wraps tool fns into the default "codemode" provider.
    fn codemode_provider(fns: Vec<(&str, ToolFn)>) -> ResolvedProvider {
        provider("codemode", fns)
    }

    fn provider(name: &str, fns: Vec<(&str, ToolFn)>) -> ResolvedProvider {
        ResolvedProvider {
            name: name.to_string(),
            fns: fns.into_iter().map(|(k, f)| (k.to_string(), f)).collect(),
            prelude: None,
        }
    }

    /// A tool that records the arguments of each call (`vi.fn`) and answers
    /// with `respond(args)`.
    fn spy<F>(respond: F) -> (ToolFn, Calls)
    where
        F: Fn(Vec<Value>) -> Result<Value, String> + Send + Sync + 'static,
    {
        let calls: Calls = Arc::new(Mutex::new(vec![]));
        let seen = Arc::clone(&calls);
        let respond = Arc::new(respond);
        let f = tool_fn(move |args| {
            let seen = Arc::clone(&seen);
            let respond = Arc::clone(&respond);
            async move {
                seen.lock().unwrap().push(args.clone());
                respond(args)
            }
        });
        (f, calls)
    }

    fn decoded(value: &Value) -> Binary {
        decode_codemode_value(value).unwrap().unwrap()
    }

    fn executor() -> QuickJsExecutor {
        QuickJsExecutor::new(QuickJsExecutorOptions::default())
    }

    mod dynamic_worker_executor {
        use super::*;

        #[tokio::test(flavor = "multi_thread")]
        async fn should_execute_simple_code_that_returns_a_value() {
            let result = executor()
                .execute("async () => 42", vec![codemode_provider(vec![])], None)
                .await;
            assert_eq!(result.result, Some(json!(42)));
            assert_eq!(result.error, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_call_tool_functions_via_codemode_proxy() {
            let (add, calls) = spy(|args| {
                Ok(json!(
                    args[0]["a"].as_i64().unwrap() + args[0]["b"].as_i64().unwrap()
                ))
            });

            let result = executor()
                .execute(
                    "async () => await codemode.add({ a: 3, b: 4 })",
                    vec![codemode_provider(vec![("add", add)])],
                    None,
                )
                .await;

            assert_eq!(result.result, Some(json!(7)));
            assert_eq!(
                *calls.lock().unwrap(),
                vec![vec![json!({ "a": 3, "b": 4 })]]
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_preserve_uint8_array_tool_arguments_and_results() {
            let (accept, _) = spy(|args| {
                // `bytes` arrives as a codec envelope on the Rust side.
                let bytes = decoded(&args[0]["bytes"]);
                assert_eq!(bytes.kind, BinaryKind::Uint8Array);
                Ok(args[0]["bytes"].clone())
            });

            let result = executor()
                .execute(
                    r#"async () => {
        const bytes = await codemode.accept({ bytes: new Uint8Array([1, 2, 3]) });
        return { isBytes: bytes instanceof Uint8Array, values: Array.from(bytes) };
      }"#,
                    vec![codemode_provider(vec![("accept", accept)])],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "isBytes": true, "values": [1, 2, 3] }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_preserve_uint8_array_positional_tool_arguments_and_results() {
            let (accept, _) = spy(|args| {
                assert_eq!(args[0], json!("/x.bin"));
                let bytes = decoded(&args[1]);
                assert_eq!(bytes.kind, BinaryKind::Uint8Array);
                assert_eq!(bytes.bytes, vec![1, 2, 3]);
                Ok(args[1].clone())
            });

            let result = executor()
                .execute(
                    r#"async () => {
        const bytes = await state.accept("/x.bin", new Uint8Array([1, 2, 3]));
        return { isBytes: bytes instanceof Uint8Array, values: Array.from(bytes) };
      }"#,
                    vec![provider("state", vec![("accept", accept)])],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "isBytes": true, "values": [1, 2, 3] }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_preserve_array_buffer_tool_arguments_and_results() {
            let (accept, _) = spy(|args| {
                let buffer = decoded(&args[0]["buffer"]);
                assert_eq!(buffer.kind, BinaryKind::ArrayBuffer);
                assert_eq!(buffer.bytes, vec![4, 5, 6]);
                Ok(args[0]["buffer"].clone())
            });

            let result = executor()
                .execute(
                    r#"async () => {
        const buffer = await codemode.accept({
          buffer: new Uint8Array([4, 5, 6]).buffer
        });
        return {
          isBuffer: buffer instanceof ArrayBuffer,
          values: Array.from(new Uint8Array(buffer))
        };
      }"#,
                    vec![codemode_provider(vec![("accept", accept)])],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "isBuffer": true, "values": [4, 5, 6] }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_preserve_only_visible_bytes_from_array_buffer_views() {
            let (accept, _) = spy(|args| {
                // A view arrives as bytes (the Uint8Array path in the decoder).
                let bytes = decoded(&args[0]["bytes"]);
                assert_eq!(bytes.kind, BinaryKind::Uint8Array);
                assert_eq!(bytes.bytes, vec![20, 30]);
                Ok(encode_codemode_value(BinaryKind::Uint8Array, &bytes.bytes))
            });

            let result = executor()
                .execute(
                    r#"async () => {
        const source = new Uint8Array([10, 20, 30, 40]);
        const view = source.subarray(1, 3);
        const bytes = await codemode.accept({ bytes: view });
        return Array.from(bytes);
      }"#,
                    vec![codemode_provider(vec![("accept", accept)])],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!([20, 30])));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_handle_multiple_sequential_tool_calls() {
            let (get_weather, weather_calls) = spy(|_| Ok(json!({ "temp": 72 })));
            let (search_web, search_calls) = spy(|args| {
                let query = args[0]["query"].as_str().unwrap().to_string();
                Ok(json!({ "results": [format!("news about {query}")] }))
            });

            let code = r#"async () => {
      const weather = await codemode.getWeather({});
      const news = await codemode.searchWeb({ query: "temp " + weather.temp });
      return { weather, news };
    }"#;

            let result = executor()
                .execute(
                    code,
                    vec![codemode_provider(vec![
                        ("getWeather", get_weather),
                        ("searchWeb", search_web),
                    ])],
                    None,
                )
                .await;
            assert_eq!(
                result.result,
                Some(json!({
                    "weather": { "temp": 72 },
                    "news": { "results": ["news about temp 72"] }
                }))
            );
            assert_eq!(weather_calls.lock().unwrap().len(), 1);
            assert_eq!(search_calls.lock().unwrap().len(), 1);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_return_a_clear_error_for_provider_names_reserved_by_the_sandbox_codec() {
            let result = executor()
                .execute(
                    "async () => 42",
                    vec![provider("__stringifyForCodemode", vec![])],
                    None,
                )
                .await;

            assert_eq!(
                result.error.as_deref(),
                Some("Provider name \"__stringifyForCodemode\" is reserved")
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_return_a_clear_error_for_provider_names_that_shadow_harness_globals() {
            let executor = executor();

            for name in [
                "Promise",
                "setTimeout",
                "Error",
                "String",
                "console",
                "Object",
                "Proxy",
                "JSON",
                "Math",
                "Uint8Array",
                "ArrayBuffer",
                "btoa",
                "atob",
            ] {
                let result = executor
                    .execute("async () => 42", vec![provider(name, vec![])], None)
                    .await;
                assert_eq!(
                    result.error,
                    Some(format!("Provider name \"{name}\" is reserved"))
                );
            }
        }

        // The TypeScript's `NoopConnector extends RpcTarget`.
        struct NoopConnector;

        impl ConnectorTarget for NoopConnector {
            fn call_tool(
                &self,
                _method: String,
                _args: Option<Value>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async { Ok(Value::Null) })
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_return_a_clear_error_for_a_connector_named_string() {
            let result = executor()
                .execute(
                    "async () => 42",
                    vec![],
                    Some(ExecuteOptions {
                        connectors: vec![ConnectorBinding {
                            name: "String".to_string(),
                            binding: Arc::new(NoopConnector),
                        }],
                    }),
                )
                .await;
            assert_eq!(
                result.error.as_deref(),
                Some("Connector name \"String\" is reserved")
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_return_error_when_code_throws() {
            let result = executor()
                .execute(
                    r#"async () => { throw new Error("boom"); }"#,
                    vec![codemode_provider(vec![])],
                    None,
                )
                .await;
            assert_eq!(result.error.as_deref(), Some("boom"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_return_an_error_when_code_throws_a_non_error_value() {
            let executor = executor();

            for (code, expected) in [
                (r#"async () => { throw "x"; }"#, "x"),
                ("async () => { throw { code: 1 }; }", "[object Object]"),
                ("async () => { throw null; }", "null"),
                ("async () => { throw undefined; }", "undefined"),
            ] {
                let result = executor
                    .execute(code, vec![codemode_provider(vec![])], None)
                    .await;
                assert_eq!(result.error.as_deref(), Some(expected));
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_return_error_when_tool_function_throws() {
            let (fail, _) = spy(|_| Err("tool error".to_string()));

            let result = executor()
                .execute(
                    "async () => await codemode.fail({})",
                    vec![codemode_provider(vec![("fail", fail)])],
                    None,
                )
                .await;
            assert_eq!(result.error.as_deref(), Some("tool error"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_handle_concurrent_tool_calls_via_promise_all() {
            let slow = tool_fn(|args| async move { Ok(json!({ "id": args[0]["id"] })) });

            let code = r#"async () => {
      const [a, b, c] = await Promise.all([
        codemode.slow({ id: 1 }),
        codemode.slow({ id: 2 }),
        codemode.slow({ id: 3 })
      ]);
      return [a, b, c];
    }"#;

            let result = executor()
                .execute(code, vec![codemode_provider(vec![("slow", slow)])], None)
                .await;
            assert_eq!(
                result.result,
                Some(json!([{ "id": 1 }, { "id": 2 }, { "id": 3 }]))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_capture_console_log_output() {
            let result = executor()
                .execute(
                    r#"async () => { console.log("hello"); console.warn("careful"); return "done"; }"#,
                    vec![codemode_provider(vec![])],
                    None,
                )
                .await;

            assert_eq!(result.result, Some(json!("done")));
            let logs = result.logs.unwrap();
            assert!(logs.contains(&"hello".to_string()));
            assert!(logs.contains(&"[warn] careful".to_string()));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_handle_code_containing_backticks_and_template_literals() {
            let result = executor()
                .execute(
                    r#"async () => { return `hello ${"world"}`; }"#,
                    vec![codemode_provider(vec![])],
                    None,
                )
                .await;

            assert_eq!(result.result, Some(json!("hello world")));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_block_external_fetch_by_default_global_outbound_null() {
            let result = executor()
                .execute(
                    r#"async () => { const r = await fetch("https://example.com"); return r.status; }"#,
                    vec![codemode_provider(vec![])],
                    None,
                )
                .await;

            // Rust port: the sandbox has no `fetch` at all, so the call fails
            // with a ReferenceError.
            assert!(result.error.is_some());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_preserve_closures_in_tool_functions() {
            let secret = "api-key-123";
            let get_secret = tool_fn(move |_| async move { Ok(json!({ "key": secret })) });

            let result = executor()
                .execute(
                    "async () => await codemode.getSecret({})",
                    vec![codemode_provider(vec![("getSecret", get_secret)])],
                    None,
                )
                .await;
            assert_eq!(result.result, Some(json!({ "key": "api-key-123" })));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_make_custom_modules_importable_in_sandbox_code() {
            let executor = QuickJsExecutor::new(QuickJsExecutorOptions {
                modules: IndexMap::from([(
                    "helpers.js".to_string(),
                    r#"export function greet(name) { return "hello " + name; }"#.to_string(),
                )]),
                ..Default::default()
            });

            let code = r#"async () => {
      const { greet } = await import("helpers.js");
      return greet("world");
    }"#;

            let result = executor
                .execute(code, vec![codemode_provider(vec![])], None)
                .await;
            assert_eq!(result.result, Some(json!("hello world")));
            assert_eq!(result.error, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_not_allow_custom_modules_to_override_executor_js() {
            let executor = QuickJsExecutor::new(QuickJsExecutorOptions {
                modules: IndexMap::from([(
                    "executor.js".to_string(),
                    "export default class Evil {}".to_string(),
                )]),
                ..Default::default()
            });

            // Should still work normally — the reserved key is ignored
            let result = executor
                .execute("async () => 1 + 1", vec![codemode_provider(vec![])], None)
                .await;
            assert_eq!(result.result, Some(json!(2)));
            assert_eq!(result.error, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_normalize_code_automatically_strip_fences_wrap_expressions() {
            // Code wrapped in markdown fences — should be stripped and normalized
            let result = executor()
                .execute("```js\n1 + 1\n```", vec![codemode_provider(vec![])], None)
                .await;
            assert_eq!(result.result, Some(json!(2)));
            assert_eq!(result.error, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_normalize_bare_expressions_into_async_arrow_functions() {
            let result = executor()
                .execute("42", vec![codemode_provider(vec![])], None)
                .await;
            assert_eq!(result.result, Some(json!(42)));
            assert_eq!(result.error, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_work_with_empty_providers_array() {
            let result = executor().execute("async () => 42", vec![], None).await;
            assert_eq!(result.result, Some(json!(42)));
            assert_eq!(result.error, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_sanitize_tool_names_with_hyphens_and_dots() {
            let (list_issues, calls) = spy(|_| Ok(json!([{ "id": 1, "title": "bug" }])));

            // Note: sanitization happens in createCodeTool (tool.ts), not the executor.
            // The executor receives pre-sanitized names.
            let result = executor()
                .execute(
                    "async () => await codemode.github_list_issues({})",
                    vec![codemode_provider(vec![("github_list_issues", list_issues)])],
                    None,
                )
                .await;

            assert_eq!(result.result, Some(json!([{ "id": 1, "title": "bug" }])));
            assert_eq!(*calls.lock().unwrap(), vec![vec![json!({})]]);
        }

        // Rust-side addition: `memory_limit`.
        const ALLOCATE: &str =
            "async () => { const a = new Array(2000000).fill(7); return a.length; }";

        #[tokio::test(flavor = "multi_thread")]
        async fn a_small_memory_limit_fails_a_large_allocation() {
            let executor = QuickJsExecutor::new(QuickJsExecutorOptions {
                memory_limit: Some(2 * 1024 * 1024),
                ..Default::default()
            });

            let result = executor
                .execute(ALLOCATE, vec![codemode_provider(vec![])], None)
                .await;

            assert_eq!(result.result, None);
            assert!(
                result
                    .error
                    .expect("an error")
                    .to_lowercase()
                    .contains("out of memory")
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn the_default_memory_limit_allows_the_same_allocation() {
            let result = executor()
                .execute(ALLOCATE, vec![codemode_provider(vec![])], None)
                .await;

            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!(2000000)));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn should_include_timeout_in_execution() {
            let executor = QuickJsExecutor::new(QuickJsExecutorOptions {
                timeout: Some(100),
                ..Default::default()
            });

            let result = executor
                .execute(
                    "async () => { await new Promise(r => setTimeout(r, 5000)); return 'done'; }",
                    vec![codemode_provider(vec![])],
                    None,
                )
                .await;

            assert!(result.error.unwrap().contains("timed out"));
        }
    }

    mod multiple_providers_namespaces {
        use super::*;

        #[tokio::test(flavor = "multi_thread")]
        async fn exposes_tools_under_a_named_provider_namespace() {
            let (echo, calls) = spy(|args| Ok(json!({ "echoed": args[0]["msg"] })));

            let result = executor()
                .execute(
                    r#"async () => await myns.echo({ msg: "hello" })"#,
                    vec![provider("myns", vec![("echo", echo)])],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!({ "echoed": "hello" })));
            assert_eq!(
                *calls.lock().unwrap(),
                vec![vec![json!({ "msg": "hello" })]]
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn multiple_providers_each_get_their_own_namespace() {
            let (store_get, store_calls) = spy(|_| Ok(json!({ "from": "store" })));
            let (cache_get, cache_calls) = spy(|_| Ok(json!({ "from": "cache" })));

            let result = executor()
                .execute(
                    r#"async () => {
        const a = await store.get({});
        const b = await cache.get({});
        return { a, b };
      }"#,
                    vec![
                        provider("store", vec![("get", store_get)]),
                        provider("cache", vec![("get", cache_get)]),
                    ],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "a": { "from": "store" }, "b": { "from": "cache" } }))
            );
            assert_eq!(store_calls.lock().unwrap().len(), 1);
            assert_eq!(cache_calls.lock().unwrap().len(), 1);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn named_provider_and_codemode_coexist_in_the_same_sandbox() {
            let (add_fn, add_calls) = spy(|args| {
                Ok(json!(
                    args[0]["a"].as_i64().unwrap() + args[0]["b"].as_i64().unwrap()
                ))
            });
            let (echo_fn, _) = spy(|args| Ok(json!({ "echoed": args[0]["msg"] })));

            let result = executor()
                .execute(
                    r#"async () => {
        const sum = await codemode.add({ a: 3, b: 4 });
        const pong = await echo.ping({ msg: sum });
        return { sum, pong };
      }"#,
                    vec![
                        provider("codemode", vec![("add", add_fn)]),
                        provider("echo", vec![("ping", echo_fn)]),
                    ],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "sum": 7, "pong": { "echoed": 7 } }))
            );
            assert_eq!(
                *add_calls.lock().unwrap(),
                vec![vec![json!({ "a": 3, "b": 4 })]]
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn provider_errors_propagate_as_sandbox_errors() {
            let failing = tool_fn(|_| async { Err("provider failed".to_string()) });

            let result = executor()
                .execute(
                    "async () => await broken.doSomething({})",
                    vec![provider("broken", vec![("doSomething", failing)])],
                    None,
                )
                .await;

            assert_eq!(result.error.as_deref(), Some("provider failed"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn rejects_duplicate_provider_names() {
            let result = executor()
                .execute(
                    "async () => 1",
                    vec![provider("dup", vec![]), provider("dup", vec![])],
                    None,
                )
                .await;

            assert!(result.error.unwrap().contains("Duplicate"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn rejects_sanitized_tool_name_collisions() {
            let result = executor()
                .execute(
                    "async () => 1",
                    vec![provider(
                        "codemode",
                        vec![
                            ("foo-bar", tool_fn(|_| async { Ok(json!("hyphen")) })),
                            ("foo_bar", tool_fn(|_| async { Ok(json!("underscore")) })),
                        ],
                    )],
                    None,
                )
                .await;

            assert!(result.error.unwrap().contains("both sanitize to"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn rejects_reserved_provider_names() {
            let result = executor()
                .execute(
                    "async () => 1",
                    vec![provider("__dispatchers", vec![])],
                    None,
                )
                .await;

            assert!(result.error.unwrap().contains("reserved"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn rejects_a_provider_named_connectors_would_shadow_the_rpc_bindings() {
            let result = executor()
                .execute(
                    "async () => 1",
                    vec![provider("__connectors", vec![])],
                    None,
                )
                .await;

            assert!(result.error.unwrap().contains("reserved"));
        }
    }

    mod provider_prelude {
        use super::*;

        // step() wraps a local closure around host decide/record calls.
        const STEP_PRELUDE: &str = r#"
        codemode.step = async (seq, fn) => {
          const d = await codemode.decide(seq);
          if (d.kind === "replay") return d.result;
          const value = await fn();
          await codemode.record(value);
          return value;
        };"#;

        #[tokio::test(flavor = "multi_thread")]
        async fn lets_a_prelude_define_an_own_property_fn_that_shadows_the_dispatch_proxy() {
            let (decide, decide_calls) =
                spy(|args| Ok(json!({ "kind": "execute", "seq": args[0].as_f64().unwrap() })));
            let (record, record_calls) = spy(|_| Ok(json!(true)));

            let mut provider = codemode_provider(vec![("decide", decide), ("record", record)]);
            provider.prelude = Some(STEP_PRELUDE.to_string());

            let result = executor()
                .execute(
                    r#"async () => {
        let ran = 0;
        const v = await codemode.step(0, async () => { ran++; return 21 * 2; });
        return { v, ran };
      }"#,
                    vec![provider],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!({ "v": 42, "ran": 1 })));
            assert_eq!(*decide_calls.lock().unwrap(), vec![vec![json!(0)]]);
            assert_eq!(*record_calls.lock().unwrap(), vec![vec![json!(42)]]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn replays_a_step_result_without_running_the_closure() {
            let mut provider = codemode_provider(vec![
                (
                    "decide",
                    tool_fn(|_| async { Ok(json!({ "kind": "replay", "result": "cached" })) }),
                ),
                ("record", tool_fn(|_| async { Ok(json!(true)) })),
            ]);
            provider.prelude = Some(STEP_PRELUDE.to_string());

            let result = executor()
                .execute(
                    r#"async () => {
        let ran = false;
        const v = await codemode.step(0, async () => { ran = true; return "fresh"; });
        return { v, ran };
      }"#,
                    vec![provider],
                    None,
                )
                .await;

            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!({ "v": "cached", "ran": false })));
        }
    }

    mod tool_calls_left_pending_when_the_program_returns {
        use super::*;

        async fn wait_for(check: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !check() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            check()
        }

        // Rust port: Workers calls `[Symbol.dispose]` on a host target once
        // the sandbox holds no reference to it. Here the sandbox is the
        // QuickJS thread, so "released" is the test's `Arc` count dropping
        // back to 1 once the run has ended and the thread let go.

        /// A connector binding whose `ping` never settles on the host.
        #[derive(Default)]
        struct HangingConnector {
            calls: Mutex<Vec<(String, Option<Value>)>>,
        }

        impl ConnectorTarget for HangingConnector {
            fn call_tool(
                &self,
                method: String,
                args: Option<Value>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                self.calls.lock().unwrap().push((method, args));
                Box::pin(std::future::pending())
            }
        }

        fn connectors(conn: &Arc<HangingConnector>) -> Option<ExecuteOptions> {
            Some(ExecuteOptions {
                connectors: vec![ConnectorBinding {
                    name: "t".to_string(),
                    binding: Arc::clone(conn) as Arc<dyn ConnectorTarget>,
                }],
            })
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn releases_the_sandbox_s_hold_on_a_connector_whose_call_is_still_pending() {
            let conn = Arc::new(HangingConnector::default());
            let result = executor()
                .execute(
                    r#"async () => { t.ping({ x: "slow" }); return 1 }"#,
                    vec![],
                    connectors(&conn),
                )
                .await;
            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!(1)));

            // The unawaited call still reaches the host (fire-and-forget works)...
            assert!(wait_for(|| !conn.calls.lock().unwrap().is_empty()).await);
            assert_eq!(
                *conn.calls.lock().unwrap(),
                vec![("ping".to_string(), Some(json!({ "x": "slow" })))]
            );
            // ...and although the host never settles it, the sandbox must not stay
            // in flight on it once the program has returned.
            assert!(wait_for(|| Arc::strong_count(&conn) == 1).await);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn releases_the_sandbox_s_hold_on_a_provider_whose_call_is_still_pending() {
            let marker = Arc::new(());
            let calls = Arc::new(Mutex::new(0));
            let hang = {
                let marker = Arc::clone(&marker);
                let calls = Arc::clone(&calls);
                tool_fn(move |_| {
                    let _held = Arc::clone(&marker);
                    *calls.lock().unwrap() += 1;
                    std::future::pending()
                })
            };
            let result = executor()
                .execute(
                    "async () => { codemode.hang({}); return 1 }",
                    vec![codemode_provider(vec![("hang", hang)])],
                    None,
                )
                .await;
            assert_eq!(result.result, Some(json!(1)));
            assert!(wait_for(|| *calls.lock().unwrap() > 0).await);
            assert!(wait_for(|| Arc::strong_count(&marker) == 1).await);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn does_not_leak_across_many_programs_that_leave_a_connector_call_pending() {
            let executor = executor();
            let conn = Arc::new(HangingConnector::default());
            // More than the 10 concurrent Dynamic Workers a Durable Object may have.
            for i in 0..12 {
                let result = executor
                    .execute(
                        &format!("async () => {{ t.ping({{ i: {i} }}); return {i} }}"),
                        vec![],
                        connectors(&conn),
                    )
                    .await;
                assert_eq!(result.result, Some(json!(i)));
            }
            assert!(wait_for(|| Arc::strong_count(&conn) == 1).await);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn still_delivers_results_for_connector_calls_the_program_awaits() {
            // `release` is the TypeScript's `release`: set once the call
            // has arrived, fired by the test.
            #[derive(Default)]
            struct Waiting {
                release: Mutex<Option<oneshot::Sender<()>>>,
            }
            impl ConnectorTarget for Waiting {
                fn call_tool(
                    &self,
                    _method: String,
                    _args: Option<Value>,
                ) -> BoxFuture<'static, Result<Value, String>> {
                    let (tx, rx) = oneshot::channel::<()>();
                    *self.release.lock().unwrap() = Some(tx);
                    Box::pin(async move {
                        let _ = rx.await;
                        Ok(json!({ "pong": true }))
                    })
                }
            }
            let binding = Arc::new(Waiting::default());
            let options = Some(ExecuteOptions {
                connectors: vec![ConnectorBinding {
                    name: "t".to_string(),
                    binding: Arc::clone(&binding) as Arc<dyn ConnectorTarget>,
                }],
            });
            let exec = executor();
            let pending = exec.execute("async () => await t.ping({})", vec![], options);
            let driver = async {
                assert!(wait_for(|| binding.release.lock().unwrap().is_some()).await);
                let release = binding.release.lock().unwrap().take().unwrap();
                let _ = release.send(());
            };
            let (result, ()) = tokio::join!(pending, driver);
            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!({ "pong": true })));
        }
    }

    // Rust port: extra tests (not in executor.test.ts)

    mod quickjs_executor {
        use super::*;

        async fn run(code: &str) -> ExecuteResult {
            executor()
                .execute(code, vec![codemode_provider(vec![])], None)
                .await
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_bigint_result_comes_back_as_the_storage_bigint_envelope() {
            let result = run("async () => 10n").await;
            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(crate::codec::encode_bigint("10")));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_nested_bigint_result_is_an_envelope_at_any_depth() {
            let result =
                run("async () => ({ a: [1, { n: -(2n ** 70n) }], b: new Uint8Array([1]) })").await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({
                    "a": [1, { "n": crate::codec::encode_bigint("-1180591620717411303424") }],
                    "b": { "__codemode_binary_v1__": "Uint8Array", "data": "AQ==" },
                }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_bigint_in_tool_arguments_still_fails() {
            let (add, _calls) = spy(|_| Ok(json!(1)));
            let result = executor()
                .execute(
                    "async () => await codemode.add(10n)",
                    vec![codemode_provider(vec![("add", add)])],
                    None,
                )
                .await;
            assert_eq!(result.result, None);
            assert!(result.error.is_some());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_cpu_bound_loop_is_stopped_by_the_interrupt() {
            let executor = QuickJsExecutor::new(QuickJsExecutorOptions {
                timeout: Some(200),
                ..Default::default()
            });
            let started = Instant::now();
            let result = executor
                .execute(
                    "async () => { while (true) {} }",
                    vec![codemode_provider(vec![])],
                    None,
                )
                .await;
            let elapsed = started.elapsed();

            assert_eq!(result.error.as_deref(), Some("Execution timed out"));
            assert_eq!(result.result, None);
            assert_eq!(result.logs, None);
            assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
            assert!(
                elapsed < Duration::from_millis(200) + INTERRUPT_GRACE + Duration::from_secs(2),
                "{elapsed:?}"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn set_timeout_passes_arguments_and_clear_timeout_cancels() {
            let result = run(r#"async () => {
        const got = [];
        const id = setTimeout((a, b) => got.push(a + b), 10, "x", "y");
        const cancelled = setTimeout(() => got.push("cancelled"), 10);
        clearTimeout(cancelled);
        await new Promise(r => setTimeout(r, 60));
        return { got, idIsNumber: typeof id === "number", distinct: id !== cancelled };
      }"#)
            .await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "got": ["xy"], "idIsNumber": true, "distinct": true }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn btoa_and_atob_round_trip() {
            let result = run(r#"async () => {
        const encoded = btoa("hello \xff");
        return { encoded, decoded: atob(encoded), forgiving: atob(" aGk "), unpadded: atob("aGk") };
      }"#)
            .await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(
                    json!({ "encoded": "aGVsbG8g/w==", "decoded": "hello \u{ff}", "forgiving": "hi", "unpadded": "hi" })
                )
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn btoa_and_atob_throw_on_bad_input() {
            let result = run(r#"async () => {
        const out = [];
        for (const f of [() => btoa("Ā"), () => atob("a"), () => atob("a$b=")]) {
          try { f(); out.push("no error"); } catch (e) { out.push(e.name + ": " + e.message); }
        }
        return out;
      }"#)
            .await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!([
                    "InvalidCharacterError: The string to be encoded contains characters outside of the Latin1 range.",
                    "InvalidCharacterError: The string to be decoded is not correctly encoded.",
                    "InvalidCharacterError: The string to be decoded is not correctly encoded."
                ]))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn structured_clone_copies_each_supported_type() {
            // Expected values are what Node 26 gives for the same script.
            let result = run(r#"async () => {
  const out = {};
  const date = new Date(86400000);
  const dc = structuredClone(date);
  out.date = [dc instanceof Date, dc !== date, dc.getTime()];
  const re = /a(b)/gi; re.lastIndex = 2;
  const rc = structuredClone(re);
  out.regexp = [rc instanceof RegExp, rc !== re, rc.source, rc.flags, rc.lastIndex];
  const m = new Map([["k", { n: 1 }]]);
  const mc = structuredClone(m);
  out.map = [mc instanceof Map, mc.size, mc.get("k").n, mc.get("k") !== m.get("k")];
  const s = new Set([1, "two", [3]]);
  const sc = structuredClone(s);
  out.set = [sc instanceof Set, sc.size, sc.has(1), sc.has("two"), [...sc][2].length];
  const buf = new ArrayBuffer(8);
  new Uint8Array(buf).set([1, 2, 3, 4, 5, 6, 7, 8]);
  const bc = structuredClone(buf);
  out.buffer = [bc instanceof ArrayBuffer, bc !== buf, bc.byteLength, Array.from(new Uint8Array(bc))];
  const ta = new Uint16Array(buf, 2, 2);
  const tc = structuredClone(ta);
  out.typed = [tc instanceof Uint16Array, tc.byteOffset, tc.length, tc.buffer.byteLength, Array.from(tc)];
  const f64 = structuredClone(new Float64Array([1.5, -2]));
  out.float = [f64 instanceof Float64Array, Array.from(f64)];
  const big = structuredClone(new BigInt64Array([5n]));
  out.bigint = [big instanceof BigInt64Array, String(big[0])];
  const dv = structuredClone(new DataView(buf, 1, 3));
  out.dataview = [dv instanceof DataView, dv.byteOffset, dv.byteLength, dv.getUint8(0)];
  const e = new RangeError("bad");
  const ec = structuredClone(e);
  out.error = [ec instanceof RangeError, ec !== e, ec.name, ec.message, typeof ec.stack];
  const custom = new Error("x"); custom.name = "Custom";
  out.customError = [structuredClone(custom).name];
  const w = [structuredClone(Object(1)), structuredClone(Object("s")), structuredClone(Object(false))];
  out.wrappers = [w[0] instanceof Number, w[0].valueOf(), w[1] instanceof String, w[1].valueOf(), w[1].length, w[2] instanceof Boolean, w[2].valueOf()];
  out.prims = [structuredClone(1), structuredClone("s"), structuredClone(null), structuredClone(undefined) === undefined, Object.is(structuredClone(-0), -0), Number.isNaN(structuredClone(NaN)), String(structuredClone(10n))];
  class P { constructor() { this.a = 1; } get b() { return 2; } }
  const pc = structuredClone(new P());
  out.instance = [pc instanceof P, Object.getPrototypeOf(pc) === Object.prototype, pc.a, "b" in pc];
  const keys = structuredClone({ x: 1, [Symbol("s")]: 2 });
  out.keys = [Object.keys(keys), Object.getOwnPropertySymbols(keys).length];
  const arr = [1, , 3]; arr.extra = 4;
  const ac = structuredClone(arr);
  out.array = [Array.isArray(ac), ac.length, 1 in ac, ac.extra];
  return out;
}"#)
            .await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({
                    "date": [true, true, 86400000],
                    "regexp": [true, true, "a(b)", "gi", 0],
                    "map": [true, 1, 1, true],
                    "set": [true, 3, true, true, 1],
                    "buffer": [true, true, 8, [1, 2, 3, 4, 5, 6, 7, 8]],
                    "typed": [true, 2, 2, 8, [1027, 1541]],
                    "float": [true, [1.5, -2]],
                    "bigint": [true, "5"],
                    "dataview": [true, 1, 3, 2],
                    "error": [true, true, "RangeError", "bad", "string"],
                    "customError": ["Error"],
                    "wrappers": [true, 1, true, "s", 1, true, false],
                    "prims": [1, "s", null, true, true, true, "10"],
                    "instance": [false, true, 1, false],
                    "keys": [["x"], 0],
                    "array": [true, 3, false, 4]
                }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn structured_clone_keeps_references_throws_data_clone_errors_and_copies() {
            // Expected values are what Node 26 gives for the same script.
            let result = run(r#"async () => {
  const out = {};
  const shared = { n: 1 };
  const c = structuredClone({ a: shared, b: shared, list: [shared] });
  out.shared = [c.a === c.b, c.a === c.list[0], c.a !== shared];
  const circ = { name: "loop", list: [] };
  circ.self = circ; circ.list.push(circ);
  const cc = structuredClone(circ);
  out.circular = [cc !== circ, cc.self === cc, cc.list[0] === cc, cc.name];
  const m = new Map(); m.set("me", m);
  const mc = structuredClone(m);
  out.mapCircular = [mc.get("me") === mc, mc !== m];
  const buf = new ArrayBuffer(4);
  const bc = structuredClone({ buf, view: new Uint8Array(buf) });
  out.sharedBuffer = [bc.view.buffer === bc.buf];
  const tryClone = (v) => { try { structuredClone(v); return "no error"; } catch (e) { return [e.name, e.message, e.code]; } };
  out.fn = tryClone(() => {});
  out.nested = tryClone({ a: { b: function foo() {} } });
  out.sym = tryClone(Symbol("s"));
  out.symProp = tryClone({ a: Symbol("q") });
  out.weak = tryClone(new WeakMap());
  out.promise = tryClone(Promise.resolve());
  const orig = { a: { b: [1, 2] }, d: new Date(0), m: new Map([[1, { x: 1 }]]) };
  const cl = structuredClone(orig);
  cl.a.b.push(3); cl.a.z = 1; cl.m.get(1).x = 2; cl.d.setTime(5);
  out.original = [orig.a.b, Object.keys(orig.a), orig.m.get(1).x, orig.d.getTime()];
  return out;
}"#)
            .await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({
                    "shared": [true, true, true],
                    "circular": [true, true, true, "loop"],
                    "mapCircular": [true, true],
                    "sharedBuffer": [true],
                    "fn": ["DataCloneError", "() => {} could not be cloned.", 25],
                    "nested": ["DataCloneError", "function foo() {} could not be cloned.", 25],
                    "sym": ["DataCloneError", "Symbol(s) could not be cloned.", 25],
                    "symProp": ["DataCloneError", "Symbol(q) could not be cloned.", 25],
                    "weak": ["DataCloneError", "#<WeakMap> could not be cloned.", 25],
                    "promise": ["DataCloneError", "#<Promise> could not be cloned.", 25],
                    "original": [[1, 2], ["b"], 1, 0]
                }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn structured_clone_leaves_no_helper_global_behind() {
            let result = run(
                "async () => Object.getOwnPropertyNames(globalThis).filter(n => /clone|typedArrays|uncloneable/i.test(n))",
            )
            .await;
            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!(["structuredClone"])));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn console_methods_format_values_with_string() {
            let result = run(r#"async () => {
        console.log({}, undefined, 1.5, null, [1, 2], "s");
        console.warn("careful", 7);
        console.error(new Error("bad"));
        return 1;
      }"#)
            .await;
            assert_eq!(
                result.logs,
                Some(vec![
                    "[object Object] undefined 1.5 null 1,2 s".to_string(),
                    "[warn] careful 7".to_string(),
                    "[error] Error: bad".to_string(),
                ])
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_thrown_number_becomes_its_string() {
            let result = run("async () => { throw 42; }").await;
            assert_eq!(result.error.as_deref(), Some("42"));
            assert_eq!(result.result, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_undefined_result_is_none() {
            let result = run("async () => undefined").await;
            assert_eq!(result.result, None);
            assert_eq!(result.error, None);
            assert_eq!(result.logs, Some(vec![]));
            let result = run("async () => null").await;
            assert_eq!(result.result, Some(Value::Null));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_uint8_array_result_comes_back_as_a_codec_envelope() {
            let result = run("async () => new Uint8Array([1, 2, 3])").await;
            assert_eq!(result.error, None);
            assert_eq!(
                result.result,
                Some(json!({ "__codemode_binary_v1__": "Uint8Array", "data": "AQID" }))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_syntax_error_in_the_code_is_reported_as_an_error() {
            let result = run("async () => { +++ }").await;
            assert!(result.error.is_some());
            assert_eq!(result.result, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn connector_calls_reach_the_binding_and_control_markers_become_throws() {
            struct Recorder(Mutex<Vec<(String, Option<Value>)>>);
            impl ConnectorTarget for Arc<Recorder> {
                fn call_tool(
                    &self,
                    method: String,
                    args: Option<Value>,
                ) -> BoxFuture<'static, Result<Value, String>> {
                    self.0.lock().unwrap().push((method.clone(), args));
                    Box::pin(async move {
                        match method.as_str() {
                            "ping" => Ok(json!({ "pong": true })),
                            "pause" => Ok(json!({ "__codemode_control__": "pause" })),
                            _ => Err("host failed".to_string()),
                        }
                    })
                }
            }
            let recorder = Arc::new(Recorder(Mutex::new(vec![])));
            let result = executor()
                .execute(
                    r#"async () => {
        const pong = await conn.ping({ n: 1 });
        const noArgs = await conn.ping();
        const out = [];
        for (const m of ["pause", "boom"]) {
          try { await conn[m](); } catch (e) { out.push(e.message); }
        }
        return { pong, noArgs, out };
      }"#,
                    vec![],
                    Some(ExecuteOptions {
                        connectors: vec![ConnectorBinding {
                            name: "conn".to_string(),
                            binding: Arc::new(Arc::clone(&recorder)),
                        }],
                    }),
                )
                .await;
            assert_eq!(result.error, None);
            let out = result.result.unwrap();
            assert_eq!(out["pong"], json!({ "pong": true }));
            assert_eq!(out["noArgs"], json!({ "pong": true }));
            assert_eq!(out["out"][0], json!(PAUSE_SENTINEL_LITERAL));
            let calls = recorder.0.lock().unwrap();
            assert_eq!(calls[0], ("ping".to_string(), Some(json!({ "n": 1 }))));
            assert_eq!(calls[1], ("ping".to_string(), None));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_connector_clashing_with_a_provider_is_rejected() {
            let result = executor()
                .execute(
                    "async () => 1",
                    vec![provider("dup", vec![])],
                    Some(ExecuteOptions {
                        connectors: vec![ConnectorBinding {
                            name: "dup".to_string(),
                            binding: Arc::new(NoopConnector2),
                        }],
                    }),
                )
                .await;
            assert_eq!(
                result.error.as_deref(),
                Some("Duplicate name \"dup\" (connector clashes with provider)")
            );
            let invalid = executor()
                .execute("async () => 1", vec![provider("1bad", vec![])], None)
                .await;
            assert_eq!(
                invalid.error.as_deref(),
                Some("Provider name \"1bad\" is not a valid JavaScript identifier")
            );
        }

        struct NoopConnector2;

        impl ConnectorTarget for NoopConnector2 {
            fn call_tool(
                &self,
                _method: String,
                _args: Option<Value>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async { Ok(Value::Null) })
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_tool_call_left_pending_when_the_code_returns_does_not_break_the_runtime() {
            let slow = tool_fn(|_| async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(json!("late"))
            });
            let result = executor()
                .execute(
                    "async () => { codemode.slow({}); return 1; }",
                    vec![codemode_provider(vec![("slow", slow)])],
                    None,
                )
                .await;
            assert_eq!(result.result, Some(json!(1)));
            // Let the abandoned host call finish after the sandbox is gone.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_empty_prelude_is_skipped_like_a_missing_one() {
            let mut p = codemode_provider(vec![]);
            p.prelude = Some(String::new());
            let result = executor().execute("async () => 5", vec![p], None).await;
            assert_eq!(result.error, None);
            assert_eq!(result.result, Some(json!(5)));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn deep_recursion_comes_back_as_an_error() {
            let result = run("async () => { const f = () => f(); return f(); }").await;
            let error = result.error.expect("an error");
            assert!(error.to_lowercase().contains("stack"), "{error}");
            assert_eq!(result.result, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn many_executions_in_a_row_leave_no_threads_behind() {
            // Each tool closure holds a clone of `token`; the sandbox thread
            // owns the dispatcher, so the count drops back to 1 only once
            // every sandbox thread has ended.
            let token = Arc::new(());
            let executor = executor();
            for i in 0..50 {
                let held = Arc::clone(&token);
                let tool = tool_fn(move |_| {
                    let _held = Arc::clone(&held);
                    async { Ok(json!(1)) }
                });
                let result = executor
                    .execute(
                        &format!("async () => (await codemode.one({{}})) + {i}"),
                        vec![codemode_provider(vec![("one", tool)])],
                        None,
                    )
                    .await;
                assert_eq!(result.result, Some(json!(1 + i)));
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&token) > 1 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(Arc::strong_count(&token), 1);
        }

        // The host side of each call must start in JavaScript call order, as
        // it does over Workers RPC: the durable runtime numbers calls by it.
        // These tests record from the *synchronous* body of the tool or
        // connector (before any `async` block), on a multi-thread runtime.

        const ORDER_RUNS: usize = 50;
        const ORDER_CALLS: usize = 30;

        fn recording_tool(seen: &Arc<Mutex<Vec<i64>>>) -> ToolFn {
            let seen = Arc::clone(seen);
            Arc::new(move |args: Vec<Value>| {
                seen.lock()
                    .unwrap()
                    .push(args[0].as_i64().expect("an integer"));
                Box::pin(async { Ok(Value::Null) })
            })
        }

        struct RecordingConnector {
            seen: Arc<Mutex<Vec<i64>>>,
        }

        impl ConnectorTarget for RecordingConnector {
            fn call_tool(
                &self,
                _method: String,
                args: Option<Value>,
            ) -> BoxFuture<'static, Result<Value, String>> {
                let value = args.and_then(|v| v.as_i64()).expect("an integer");
                self.seen.lock().unwrap().push(value);
                Box::pin(async { Ok(Value::Null) })
            }
        }

        fn connector_options(seen: &Arc<Mutex<Vec<i64>>>) -> Option<ExecuteOptions> {
            Some(ExecuteOptions {
                connectors: vec![ConnectorBinding {
                    name: "conn".to_string(),
                    binding: Arc::new(RecordingConnector {
                        seen: Arc::clone(seen),
                    }),
                }],
            })
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn tool_calls_in_a_promise_all_start_in_call_order() {
            let expected: Vec<i64> = (0..ORDER_CALLS as i64).collect();
            for run in 0..ORDER_RUNS {
                let seen = Arc::new(Mutex::new(Vec::new()));
                let result = executor()
                    .execute(
                        &format!(
                            "async () => {{ await Promise.all(Array.from({{ length: {ORDER_CALLS} }}, (_, i) => codemode.rec(i))); return 1; }}"
                        ),
                        vec![codemode_provider(vec![("rec", recording_tool(&seen))])],
                        None,
                    )
                    .await;
                assert_eq!(result.error, None);
                assert_eq!(*seen.lock().unwrap(), expected, "run {run}");
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn connector_calls_in_a_promise_all_start_in_call_order() {
            let expected: Vec<i64> = (0..ORDER_CALLS as i64).collect();
            for run in 0..ORDER_RUNS {
                let seen = Arc::new(Mutex::new(Vec::new()));
                let result = executor()
                    .execute(
                        &format!(
                            "async () => {{ await Promise.all(Array.from({{ length: {ORDER_CALLS} }}, (_, i) => conn.rec(i))); return 1; }}"
                        ),
                        vec![codemode_provider(vec![])],
                        connector_options(&seen),
                    )
                    .await;
                assert_eq!(result.error, None);
                assert_eq!(*seen.lock().unwrap(), expected, "run {run}");
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn mixed_tool_and_connector_calls_start_in_call_order() {
            let expected: Vec<i64> = (0..ORDER_CALLS as i64).collect();
            for run in 0..ORDER_RUNS {
                let seen = Arc::new(Mutex::new(Vec::new()));
                let result = executor()
                    .execute(
                        &format!(
                            "async () => {{ await Promise.all(Array.from({{ length: {ORDER_CALLS} }}, (_, i) => i % 2 ? conn.rec(i) : codemode.rec(i))); return 1; }}"
                        ),
                        vec![codemode_provider(vec![("rec", recording_tool(&seen))])],
                        connector_options(&seen),
                    )
                    .await;
                assert_eq!(result.error, None);
                assert_eq!(*seen.lock().unwrap(), expected, "run {run}");
            }
        }
    }
}
