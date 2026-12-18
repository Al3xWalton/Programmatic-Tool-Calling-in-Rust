//! Port of packages/codemode/src/proxy-tool.ts (codemode 0.5.9, 4d40001).
//!
//! Model-facing proxy tool.
//!
//! One AI SDK tool with `{ code: string }`. Code runs in the Executor sandbox.
//! The CodemodeRuntime facet makes execution durable via abort-and-replay:
//! every tool call is logged; reads execute and record; approval-required
//! actions abort the run; `continue` replays the log and runs the approved action.
//!
//! Inside the sandbox:
//!   - Connector SDKs as globals: `<connector>.<method>(...)`
//!   - Platform SDK: `codemode.search/describe/step/run`
//!
//! ## Sequencing
//!
//! The host (this module) owns the replay cursor: a per-run counter allocates a
//! `seq` for every connector call and every `codemode.step` in the order they
//! happen, and threads `executionId` + `seq` to the facet. The facet keeps no
//! in-memory cursor, so runs are safe across hibernation and can run
//! concurrently without clobbering one another.
//!
//! Rust port: only what the TypeScript exports is `pub`; the rest is private,
//! and the tests reach it through `super::`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;
use tokio::task::JoinSet;

use crate::codec::json_view;
use crate::connectors::types::Replay;
use crate::connectors::{
    CodemodeConnector, ConnectorDescription, ExecutionEndStatus, PassEndStatus, ToolAnnotations,
    ToolExecuteContext, describe_target, search_connectors,
};
use crate::executor::{CONNECTOR_CONTROL_KEY, PAUSE_SENTINEL_LITERAL};
use crate::executor_types::{
    BoxFuture, ConnectorBinding, ConnectorTarget, Executor, ResolvedProvider, ToolFn, tool_fn,
};
use crate::js::{js_trim, json_stringify, utf16_len};
use crate::json_schema_types::js_to_string;
use crate::normalize::normalize_code;
use crate::run_code::run_code;
use crate::runtime::{
    BeginOptions, CodemodeRuntime, ExecutionState, ExecutionStatus, MAX_DURABLE_VALUE_BYTES,
    PendingAction, STEP_CONNECTOR, ToolDecision, ToolLogEntry, too_large_message,
};
use crate::snippet::{SaveSnippetOptions, Snippet};
use crate::truncate::truncate_result;

// Connector annotations, flattened to "connector.method" → annotation.
// Rust port: a `Record` keeps insertion order, as an `IndexMap` does.
type AnnotationMap = IndexMap<String, ToolAnnotations>;

/// The RPC surface of the CodemodeRuntime facet, as the proxy tool uses it.
///
/// Declared explicitly rather than relying on `Fetcher<CodemodeRuntime>`: the
/// RPC type transform collapses discriminated unions like `ToolDecision`
/// (the `unknown` payload doesn't survive serialization inference), which would
/// break `decision.kind` narrowing. This interface keeps the domain types intact.
// Rust port: the TypeScript interface is not exported. Here it is `pub`,
// because `FacetHost::with_runtime` (which tests use for a mock) and
// `get_codemode_runtime` hand it out. Each method returns a `BoxFuture` so the
// trait is usable as `dyn RuntimeStub`, and `Err(String)` stands for a thrown
// `Error`'s message. Arguments are as `CodemodeRuntime` takes them: `None` is
// `undefined`, and `args`, `result` and `logs` are borrowed.
pub trait RuntimeStub: Send + Sync {
    fn begin<'a>(
        &'a self,
        code: &'a str,
        options: Option<BeginOptions>,
    ) -> BoxFuture<'a, Result<String, String>>;
    fn resume<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<ExecutionState>, String>>;
    #[allow(clippy::too_many_arguments)]
    fn decide<'a>(
        &'a self,
        execution_id: &'a str,
        seq: i64,
        connector: &'a str,
        method: &'a str,
        args: Option<&'a Value>,
        requires_approval: bool,
        ephemeral: bool,
    ) -> BoxFuture<'a, Result<ToolDecision, String>>;
    fn record_result<'a>(
        &'a self,
        execution_id: &'a str,
        seq: i64,
        result: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn complete<'a>(
        &'a self,
        execution_id: &'a str,
        result: Option<&'a Value>,
        logs: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn fail<'a>(
        &'a self,
        execution_id: &'a str,
        error: &'a str,
        logs: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn list_pending<'a>(
        &'a self,
        execution_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<PendingAction>, String>>;
    fn reject<'a>(&'a self, seq: i64, execution_id: &'a str)
    -> BoxFuture<'a, Result<bool, String>>;
    fn expire_paused(&self, max_age_ms: Option<i64>) -> BoxFuture<'_, Result<Vec<String>, String>>;
    fn actions_to_revert<'a>(
        &'a self,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ToolLogEntry>, String>>;
    fn mark_reverted<'a>(
        &'a self,
        seq: i64,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn mark_rolled_back<'a>(&'a self, execution_id: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn get_execution<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ExecutionState>, String>>;
    fn list_executions(
        &self,
        limit: Option<i64>,
    ) -> BoxFuture<'_, Result<Vec<ExecutionState>, String>>;
    fn delete_execution<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>>;
    fn prune_executions(&self, keep: Option<i64>) -> BoxFuture<'_, Result<usize, String>>;
    fn save_snippet<'a>(
        &'a self,
        name: &'a str,
        options: SaveSnippetOptions,
    ) -> BoxFuture<'a, Result<Snippet, String>>;
    fn get_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Snippet>, String>>;
    fn list_snippets(&self) -> BoxFuture<'_, Result<Vec<Snippet>, String>>;
    fn delete_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<bool, String>>;
}

// Rust port: `CodemodeRuntime` is the facet itself; each method is a thin
// delegate to the inherent one of the same name.
impl RuntimeStub for CodemodeRuntime {
    fn begin<'a>(
        &'a self,
        code: &'a str,
        options: Option<BeginOptions>,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(CodemodeRuntime::begin(self, code, options))
    }
    fn resume<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<ExecutionState>, String>> {
        Box::pin(CodemodeRuntime::resume(self, id))
    }
    fn decide<'a>(
        &'a self,
        execution_id: &'a str,
        seq: i64,
        connector: &'a str,
        method: &'a str,
        args: Option<&'a Value>,
        requires_approval: bool,
        ephemeral: bool,
    ) -> BoxFuture<'a, Result<ToolDecision, String>> {
        Box::pin(CodemodeRuntime::decide(
            self,
            execution_id,
            seq,
            connector,
            method,
            args,
            requires_approval,
            ephemeral,
        ))
    }
    fn record_result<'a>(
        &'a self,
        execution_id: &'a str,
        seq: i64,
        result: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(CodemodeRuntime::record_result(
            self,
            execution_id,
            seq,
            result,
        ))
    }
    fn complete<'a>(
        &'a self,
        execution_id: &'a str,
        result: Option<&'a Value>,
        logs: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(CodemodeRuntime::complete(self, execution_id, result, logs))
    }
    fn fail<'a>(
        &'a self,
        execution_id: &'a str,
        error: &'a str,
        logs: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(CodemodeRuntime::fail(self, execution_id, error, logs))
    }
    fn list_pending<'a>(
        &'a self,
        execution_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<PendingAction>, String>> {
        Box::pin(CodemodeRuntime::list_pending(self, execution_id))
    }
    fn reject<'a>(
        &'a self,
        seq: i64,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(CodemodeRuntime::reject(self, seq, execution_id))
    }
    fn expire_paused(&self, max_age_ms: Option<i64>) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(CodemodeRuntime::expire_paused(self, max_age_ms))
    }
    fn actions_to_revert<'a>(
        &'a self,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ToolLogEntry>, String>> {
        Box::pin(CodemodeRuntime::actions_to_revert(self, execution_id))
    }
    fn mark_reverted<'a>(
        &'a self,
        seq: i64,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(CodemodeRuntime::mark_reverted(self, seq, execution_id))
    }
    fn mark_rolled_back<'a>(&'a self, execution_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(CodemodeRuntime::mark_rolled_back(self, execution_id))
    }
    fn get_execution<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ExecutionState>, String>> {
        Box::pin(CodemodeRuntime::get_execution(self, id))
    }
    fn list_executions(
        &self,
        limit: Option<i64>,
    ) -> BoxFuture<'_, Result<Vec<ExecutionState>, String>> {
        Box::pin(CodemodeRuntime::list_executions(self, limit))
    }
    fn delete_execution<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(CodemodeRuntime::delete_execution(self, id))
    }
    fn prune_executions(&self, keep: Option<i64>) -> BoxFuture<'_, Result<usize, String>> {
        Box::pin(CodemodeRuntime::prune_executions(self, keep))
    }
    fn save_snippet<'a>(
        &'a self,
        name: &'a str,
        options: SaveSnippetOptions,
    ) -> BoxFuture<'a, Result<Snippet, String>> {
        Box::pin(CodemodeRuntime::save_snippet(self, name, options))
    }
    fn get_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Snippet>, String>> {
        Box::pin(CodemodeRuntime::get_snippet(self, name))
    }
    fn list_snippets(&self) -> BoxFuture<'_, Result<Vec<Snippet>, String>> {
        Box::pin(CodemodeRuntime::list_snippets(self))
    }
    fn delete_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(CodemodeRuntime::delete_snippet(self, name))
    }
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyToolInput {
    pub code: String,
}

// Rust port: a TypeScript union discriminated by `status` is an enum tagged
// the same way. Fields serialize in the order written here (`status` first),
// which is the key order the model sees; `None` (`undefined`) is left out.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum ProxyToolOutput {
    Completed {
        execution_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        logs: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        calls: Option<Vec<Option<ToolLogEntry>>>,
    },
    Paused {
        execution_id: String,
        pending: Vec<PendingAction>,
        #[serde(skip_serializing_if = "Option::is_none")]
        calls: Option<Vec<Option<ToolLogEntry>>>,
    },
    // Execution errors (a thrown sandbox error or a replay divergence) are
    // returned, not thrown: the model sees the failure as a tool result it can
    // reason about, and the agent loop isn't broken by an exception. The failure
    // is also recorded on the execution (status "error") for the audit trail.
    Error {
        execution_id: String,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        logs: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        calls: Option<Vec<Option<ToolLogEntry>>>,
    },
}

/// Shape the final result before it is returned to the model. Runs on a
/// completed run only (not on pause/error), after the raw result is recorded on
/// the execution — so the audit trail keeps the full value while the model sees
/// the transformed one. A common use is `truncateResult` to cap response size.
// Rust port: `(result: unknown) => unknown | Promise<unknown>` is a boxed
// async function. `None` is `undefined`, and a throw is `Err` with its message.
pub type TransformResult =
    Arc<dyn Fn(Option<Value>) -> BoxFuture<'static, Result<Option<Value>, String>> + Send + Sync>;

// Rust port: `ctx` is an `Arc<FacetHost>` (see `FacetHost`), and the connectors
// and executor are shared trait objects.
pub struct CreateProxyToolOptions {
    pub ctx: Arc<FacetHost>,
    pub connectors: Vec<Arc<dyn CodemodeConnector>>,
    pub executor: Arc<dyn Executor>,
    /// Runtime name — the durable identity of this runtime's facet (executions,
    /// snippets). Defaults to `"default"`. Use distinct names for runtimes that
    /// should not share history. Adding or removing connectors does NOT change
    /// the identity: each execution/snippet records the connector names it needs,
    /// and resuming/re-running verifies they are still configured.
    pub name: Option<String>,
    pub description: Option<String>,
    /// One-line hints rendered next to each connector in the default tool
    /// description (keyed by connector name). Use them to tell the model what a
    /// namespace is for — e.g. `{ state: "the workspace filesystem" }` — without
    /// it having to run a `codemode.search` discovery pass first. Ignored when a
    /// custom `description` is given.
    pub connector_hints: Option<IndexMap<String, String>>,
    /// Terminal executions retained per runtime. Defaults to 50.
    pub max_executions: Option<i64>,
    /// Optionally reshape the model-facing result (e.g. truncate).
    pub transform_result: Option<TransformResult>,
}

// ---------------------------------------------------------------------------
// Schema + pause sentinel
// ---------------------------------------------------------------------------

// Rust port: `path` holds the keys as strings (`PropertyKey` also allows
// numbers and symbols); the proxy schema never sets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandardSchemaIssue {
    pub message: String,
    pub path: Option<Vec<String>>,
}

// Rust port: the TypeScript type is a Standard Schema object, `{ "~standard":
// { version, vendor, types, validate, jsonSchema: { input(options),
// output(options) } } }`. That shape is for JavaScript consumers (the AI SDK,
// TanStack AI) and can't be ported, so the same facts are a unit struct: the
// `VENDOR` and `VERSION` consts, `validate`, and `json_schema` (which is what
// both `jsonSchema.input` and `jsonSchema.output` return; their `options`
// argument is ignored, as it is there). `types` is a compile-time hint with no
// Rust form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyToolInputSchema;

impl ProxyToolInputSchema {
    pub const VERSION: u32 = 1;
    pub const VENDOR: &'static str = "@cloudflare/codemode";

    /// `proxyJsonSchema`.
    pub fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": { "type": "string" }
            },
            "required": ["code"],
            "additionalProperties": false
        })
    }

    pub fn validate(&self, value: &Value) -> Result<ProxyToolInput, Vec<StandardSchemaIssue>> {
        // `typeof value === "object" && value !== null && "code" in value &&
        // typeof value.code === "string"`; an array has no `code`.
        if let Some(code) = value
            .as_object()
            .and_then(|object| object.get("code"))
            .and_then(Value::as_str)
        {
            return Ok(ProxyToolInput {
                code: code.to_string(),
            });
        }

        Err(vec![StandardSchemaIssue {
            message: "Expected an object with a string code property".to_string(),
            path: None,
        }])
    }
}

// Rust port: `proxySchema`.
const PROXY_SCHEMA: ProxyToolInputSchema = ProxyToolInputSchema;

// Rust port: the TypeScript declares its own `PAUSE_SENTINEL` and
// `CONTROL_KEY` with a "keep in sync" comment (the sandbox side lives in
// executor.ts). Here `executor.rs`'s `PAUSE_SENTINEL_LITERAL` and
// `CONNECTOR_CONTROL_KEY` are used directly, so they cannot drift.
//
// Sandbox-side marker thrown to abort the run on a pause. The proxy tool
// detects the pause via the facet's recorded state, not this message.
const PAUSE_SENTINEL: &str = PAUSE_SENTINEL_LITERAL;

// Connector bindings return a control marker — `{ [CONTROL_KEY]: "pause" }` or
// `{ [CONTROL_KEY]: "error", message }` — rather than throwing across RPC. The
// sandbox connector proxy (see executor.ts CONNECTOR_CONTROL_KEY) detects it and
// throws locally. Keep these two in sync.
const CONTROL_KEY: &str = CONNECTOR_CONTROL_KEY;

// Sandbox-side definition of `codemode.step(name, fn)`. Assigned as an own
// property on the codemode namespace so it shadows the dispatch proxy. It
// wraps the local closure: ask the host whether to replay (return recorded
// value) or execute (run fn, record the result). This is the explicit
// side-effect boundary that makes replay correct for arbitrary work.
// Rust port: `String.raw` with `${PAUSE_SENTINEL}` is a raw string through
// `format!` (so the JavaScript's braces are doubled).
fn step_prelude() -> String {
    format!(
        r#"
    codemode.step = async (name, fn) => {{
      const decision = await codemode.__stepDecide(name);
      if (decision.kind === "replay") return decision.result;
      // Anything other than "execute" (i.e. a pause from divergence) aborts
      // the run; the reason is recorded on the execution.
      if (decision.kind !== "execute") throw new Error("{PAUSE_SENTINEL}");
      const value = await fn();
      await codemode.__stepRecord(decision.seq, value);
      return value;
    }};"#
    )
}

// ---------------------------------------------------------------------------
// Host-side replay cursor — allocates seq per call/step, in order.
// ---------------------------------------------------------------------------

// Rust port: a cheap clone around a shared counter, so the bindings and the
// platform provider (and a snippet run, which builds a provider again) share
// one sequence. `next()` counts from 0.
#[derive(Clone, Default)]
struct Cursor(Arc<AtomicI64>);

impl Cursor {
    fn new() -> Self {
        Cursor::default()
    }

    fn next(&self) -> i64 {
        self.0.fetch_add(1, AtomicOrdering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Connector binding — an RpcTarget the sandbox calls via Workers RPC.
//
// Live RPC references can only be serialized as RPC call arguments (not via
// Worker env), and a plain object with a function property can't be cloned at
// all — so the binding MUST be an RpcTarget passed as an evaluate() argument.
// ---------------------------------------------------------------------------

// Rust port: `handle` is the TypeScript's `#handle`. `call_tool` runs it
// straight away, in the synchronous body of the call: since 4d2427a the
// executor calls `call_tool` in JavaScript call order, and the handle takes
// its replay `seq` from the cursor before it returns its future.
type CallHandle =
    Arc<dyn Fn(String, Option<Value>) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

struct ConnectorCallTarget {
    handle: CallHandle,
}

impl ConnectorCallTarget {
    fn new(handle: CallHandle) -> Self {
        ConnectorCallTarget { handle }
    }
}

impl ConnectorTarget for ConnectorCallTarget {
    fn call_tool(
        &self,
        method: String,
        args: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        (self.handle)(method, args)
    }
}

// ---------------------------------------------------------------------------
// Setup — connectors + runtime facet
// ---------------------------------------------------------------------------

// Rust port: the connectors are `Arc`s, and the map is an `IndexMap` (a
// JavaScript `Map` keeps insertion order).
struct Setup {
    connectors_by_name: IndexMap<String, Arc<dyn CodemodeConnector>>,
    descriptions: Vec<ConnectorDescription>,
    annotations: AnnotationMap,
}

async fn load_setup(connectors: &[Arc<dyn CodemodeConnector>]) -> Result<Setup, String> {
    let mut connectors_by_name: IndexMap<String, Arc<dyn CodemodeConnector>> = IndexMap::new();
    let mut descriptions: Vec<ConnectorDescription> = Vec::new();
    let mut annotations: AnnotationMap = IndexMap::new();

    for connector in connectors {
        let name = connector.name();
        let description = connector.describe().await?;
        connectors_by_name.insert(name.clone(), Arc::clone(connector));
        if let Some(described) = &description.annotations {
            for (method, annotation) in described {
                annotations.insert(format!("{name}.{method}"), annotation.clone());
            }
        }
        descriptions.push(description);
    }

    Ok(Setup {
        connectors_by_name,
        descriptions,
        annotations,
    })
}

// ---------------------------------------------------------------------------
// Execution teardown — fire the connector lifecycle hook on a terminal status
// ---------------------------------------------------------------------------

/// Notify every connector that an execution reached a terminal state so it can
/// dispose any per-execution resource (e.g. a browser session). Deliberately
/// *not* called on pause — a paused run may resume later. Hook rejections are
/// swallowed: teardown must never turn a finished run into a failure.
///
/// Fires for every connector regardless of whether it took part in the run —
/// connectors that own no per-execution state default to a no-op.
// Rust port: `Promise.all` over the hooks is a `JoinSet`: each hook is spawned
// as a task that owns its `Arc` connector, so the hooks run concurrently, and
// the set is joined fully. A hook cannot return an error here (it returns
// `()`), so what is swallowed is a panic, which `join_next` reports as an
// `Err`. Needs a Tokio runtime, as spawning does.
pub async fn dispose_connectors(
    connectors: &[Arc<dyn CodemodeConnector>],
    execution_id: &str,
    status: ExecutionEndStatus,
) {
    let mut hooks = JoinSet::new();
    for connector in connectors {
        let connector = Arc::clone(connector);
        let execution_id = execution_id.to_string();
        hooks.spawn(async move {
            connector.dispose_execution(&execution_id, status).await;
        });
    }
    // Intentionally ignored — see doc comment.
    while hooks.join_next().await.is_some() {}
}

/// Notify every connector that an execution pass ended — including a pause,
/// where `disposeExecution` deliberately does not fire — so per-pass resources
/// (open sockets, leases) can be released. Rejections are swallowed for the
/// same reason as `disposeConnectors`.
// Rust port: a `JoinSet`, as in `dispose_connectors`.
async fn notify_pass_end(
    connectors: &[Arc<dyn CodemodeConnector>],
    execution_id: &str,
    status: PassEndStatus,
) {
    let mut hooks = JoinSet::new();
    for connector in connectors {
        let connector = Arc::clone(connector);
        let execution_id = execution_id.to_string();
        hooks.spawn(async move {
            connector.on_pass_end(&execution_id, status).await;
        });
    }
    // Intentionally ignored — see doc comment.
    while hooks.join_next().await.is_some() {}
}

/// Reject reserved and duplicate connector namespaces up front. Duplicates
/// would silently shadow each other in the sandbox (last one wins).
// Rust port: takes a slice rather than an `Iterable`, and returns the thrown
// `Error`'s message as `Err`.
pub fn validate_connector_names(connectors: &[Arc<dyn CodemodeConnector>]) -> Result<(), String> {
    let mut seen: HashSet<String> = HashSet::new();
    for connector in connectors {
        let name = connector.name();
        if name == "codemode" {
            return Err(
                "Connector name \"codemode\" is reserved for the codemode platform SDK."
                    .to_string(),
            );
        }
        if seen.contains(&name) {
            return Err(format!(
                "Duplicate connector name \"{name}\" — each connector needs a unique \
                 namespace (pass a distinct `name` option)."
            ));
        }
        seen.insert(name);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Connector bindings — every call routes through the runtime for a decision
// ---------------------------------------------------------------------------

fn build_connector_bindings(
    setup: &Arc<Setup>,
    runtime: &Arc<dyn RuntimeStub>,
    execution_id: &str,
    cursor: &Cursor,
) -> Vec<ConnectorBinding> {
    setup
        .descriptions
        .iter()
        .map(|desc| {
            let name = desc.name.clone();
            let setup = Arc::clone(setup);
            let runtime = Arc::clone(runtime);
            let execution_id = execution_id.to_string();
            let cursor = cursor.clone();
            let handle: CallHandle = Arc::new(move |method: String, args: Option<Value>| {
                // Rust port: everything order-dependent happens here, before
                // the future is returned: the executor runs this body in
                // JavaScript call order, so `seq` is allocated in call order.
                let seq = cursor.next();
                let annotation = setup.annotations.get(&format!("{name}.{method}"));
                let requires_approval = annotation
                    .and_then(|a| a.requires_approval)
                    .unwrap_or(false);
                let ephemeral = annotation.and_then(|a| a.replay) == Some(Replay::Reexecute);

                let name = name.clone();
                let setup = Arc::clone(&setup);
                let runtime = Arc::clone(&runtime);
                let execution_id = execution_id.clone();
                Box::pin(async move {
                    // The RpcTarget method must ALWAYS resolve — never reject. A rejection
                    // across the sandbox→host RPC boundary is tracked as an unhandled
                    // rejection on the host even though the sandbox awaits it. So every
                    // outcome, including a genuine error, is returned as a value: a result, a
                    // pause marker, or an error marker. The sandbox proxy turns the pause/
                    // error markers into a local throw, which the run's own try/catch handles
                    // (and which surfaces as an "error" execution exactly as a raw throw did).
                    // Rust port: a panic inside a connector is the executor's to
                    // handle (it treats a panicking host call as a thrown error).
                    let outcome: Result<Value, String> = async {
                        let decision = runtime
                            .decide(
                                &execution_id,
                                seq,
                                &name,
                                &method,
                                args.as_ref(),
                                requires_approval,
                                ephemeral,
                            )
                            .await?;

                        let decision_seq = match decision {
                            // Rust port: a result of `undefined` becomes `null`: a
                            // connector call can't return `undefined` here.
                            ToolDecision::Replay { result } => {
                                return Ok(result.unwrap_or(Value::Null));
                            }
                            ToolDecision::Pause { .. } => {
                                return Ok(json!({ CONTROL_KEY: "pause" }));
                            }
                            ToolDecision::Execute { seq } => seq,
                        };

                        let connector = setup
                            .connectors_by_name
                            .get(&name)
                            .ok_or_else(|| format!("Unknown connector: {name}"))?;
                        let result = connector
                            .execute_tool(
                                &method,
                                args.clone(),
                                Some(ToolExecuteContext {
                                    execution_id: execution_id.clone(),
                                }),
                            )
                            .await?;
                        runtime
                            .record_result(&execution_id, decision_seq, Some(&result))
                            .await?;
                        Ok(result)
                    }
                    .await;

                    match outcome {
                        Ok(value) => Ok(value),
                        Err(message) => {
                            // Log the original error (with its stack) on the host: returning a
                            // marker keeps the RPC call from rejecting, but a genuine failure still
                            // deserves a host-side trace for debugging. The message also reaches the
                            // model and the audit trail via the run's "error" outcome.
                            eprintln!(
                                "codemode: {name}.{method} failed (execution {execution_id}) {message}"
                            );
                            Ok(json!({ CONTROL_KEY: "error", "message": message }))
                        }
                    }
                })
            });
            ConnectorBinding {
                name: desc.name.clone(),
                binding: Arc::new(ConnectorCallTarget::new(handle)),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Platform provider — codemode namespace
// ---------------------------------------------------------------------------

// Rust port: the TypeScript's `run` closure refers to the `provider` that
// contains it. A Rust value can't hold a closure that holds itself, so what
// the provider needs lives in one shared `Arc`, and `run` builds a fresh
// provider from the same `Arc` (`platform_provider`). The cursor, setup,
// runtime and bindings are shared, so a snippet's calls continue this run's
// log, as they do in the TypeScript.
struct PlatformShared {
    setup: Arc<Setup>,
    bindings: Vec<ConnectorBinding>,
    runtime: Arc<dyn RuntimeStub>,
    executor: Arc<dyn Executor>,
    execution_id: String,
    cursor: Cursor,
}

fn create_platform_provider(
    setup: &Arc<Setup>,
    bindings: &[ConnectorBinding],
    runtime: &Arc<dyn RuntimeStub>,
    executor: &Arc<dyn Executor>,
    execution_id: &str,
    cursor: &Cursor,
) -> ResolvedProvider {
    platform_provider(Arc::new(PlatformShared {
        setup: Arc::clone(setup),
        bindings: bindings.to_vec(),
        runtime: Arc::clone(runtime),
        executor: Arc::clone(executor),
        execution_id: execution_id.to_string(),
        cursor: cursor.clone(),
    }))
}

// `String(args[i])`: `"undefined"` when the argument is absent.
fn string_arg(args: &[Value], index: usize) -> String {
    args.get(index)
        .map_or_else(|| "undefined".to_string(), js_to_string)
}

fn to_json<T: Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|err| err.to_string())
}

// Rust port: `Number(seq)` for the sequence number `__stepRecord` is given.
// The prelude passes the `seq` it was handed, so a number is expected; a
// numeric string is accepted as `Number("3")` would. Anything that is not a
// whole, finite number (including what JavaScript would turn into `NaN`, a
// fraction or a huge value) is an error, since a log position must be an
// integer.
fn number_to_seq(value: &Value) -> Result<i64, String> {
    let number = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let trimmed = js_trim(s);
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    match number {
        Some(n) if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
            Ok(n as i64)
        }
        _ => Err(format!(
            "codemode.__stepRecord: seq must be a whole number, got {}",
            json_stringify(value)
        )),
    }
}

fn platform_provider(shared: Arc<PlatformShared>) -> ResolvedProvider {
    let mut fns: IndexMap<String, ToolFn> = IndexMap::new();

    // Discovery
    let s = Arc::clone(&shared);
    fns.insert(
        "search".to_string(),
        tool_fn(move |args| {
            let shared = Arc::clone(&s);
            async move {
                let query = string_arg(&args, 0);
                let snippets = shared.runtime.list_snippets().await?;
                to_json(&search_connectors(
                    &query,
                    &shared.setup.descriptions,
                    Some(&snippets),
                ))
            }
        }),
    );

    let s = Arc::clone(&shared);
    fns.insert(
        "describe".to_string(),
        tool_fn(move |args| {
            let shared = Arc::clone(&s);
            async move {
                let target = string_arg(&args, 0);
                let snippets = shared.runtime.list_snippets().await?;
                to_json(&describe_target(
                    &target,
                    &shared.setup.descriptions,
                    Some(&snippets),
                ))
            }
        }),
    );

    // Snippets — durable saved scripts the developer promoted
    let s = Arc::clone(&shared);
    fns.insert(
        "run".to_string(),
        tool_fn(move |args| {
            let shared = Arc::clone(&s);
            async move {
                let name = string_arg(&args, 0);
                let Some(snippet) = shared.runtime.get_snippet(&name).await? else {
                    return Ok(json!({ "error": format!("Snippet \"{name}\" not found.") }));
                };
                // The snippet recorded the connectors its source execution ran with;
                // refuse with a clear error when one is no longer configured rather
                // than failing partway through the script.
                let available: HashSet<String> =
                    shared.setup.connectors_by_name.keys().cloned().collect();
                let missing = missing_connectors(snippet.connectors.as_deref(), &available);
                if !missing.is_empty() {
                    return Ok(json!({
                        "error": format!(
                            "Snippet \"{name}\" requires connector(s) {} that are not \
                             configured on this runtime.",
                            quoted_list(&missing)
                        )
                    }));
                }
                // Snippets are saved execution code, so they may use the codemode
                // SDK (e.g. codemode.step) — run them with this same provider, which
                // shares the cursor so the snippet's calls continue this run's log.
                //
                // The stored snippet is the model's raw code, which may carry markdown
                // fences or be a statement block — embedding it directly as an
                // expression would be a syntax error. Normalize it to a valid arrow
                // expression first (the same transform the executor applies to a fresh
                // run); `runCode` then normalizes the outer wrapper as usual.
                let snippet_expr = normalize_code(&snippet.code);
                // `JSON.stringify(undefined)` is `undefined`, which a template prints.
                let input = args
                    .get(1)
                    .map_or_else(|| "undefined".to_string(), json_stringify);
                let code = format!(
                    "async () => {{\n  const snippet = ({snippet_expr});\n  return await snippet({input});\n}}"
                );
                let result = run_code(
                    &code,
                    shared.executor.as_ref(),
                    vec![platform_provider(Arc::clone(&shared))],
                    Some(shared.bindings.clone()),
                )
                .await?;
                // Rust port: a result of `undefined` becomes `null`: a `ToolFn`
                // can't return `undefined`.
                Ok(result.result.unwrap_or(Value::Null))
            }
        }),
    );

    // Host primitives backing the codemode.step() prelude. The closure
    // can't cross the RPC boundary, so step decides + records here while the
    // sandbox runs the closure locally only when told to execute.
    let s = Arc::clone(&shared);
    fns.insert(
        "__stepDecide".to_string(),
        tool_fn(move |args| {
            // Rust port: `cursor.next()` is taken here, in the synchronous body,
            // before the future is returned, so steps are numbered in call order
            // along with connector calls.
            let seq = s.cursor.next();
            let shared = Arc::clone(&s);
            async move {
                let name = string_arg(&args, 0);
                let decision = shared
                    .runtime
                    .decide(
                        &shared.execution_id,
                        seq,
                        STEP_CONNECTOR,
                        &name,
                        None,
                        false,
                        false,
                    )
                    .await?;
                to_json(&decision)
            }
        }),
    );

    let s = Arc::clone(&shared);
    fns.insert(
        "__stepRecord".to_string(),
        tool_fn(move |args| {
            let shared = Arc::clone(&s);
            async move {
                // Rust port: an absent `value` (`undefined`) is recorded as
                // `None`; see `number_to_seq` for `Number(seq)`.
                let seq = number_to_seq(args.first().unwrap_or(&Value::Null))?;
                shared
                    .runtime
                    .record_result(&shared.execution_id, seq, args.get(1))
                    .await?;
                Ok(Value::Bool(true))
            }
        }),
    );

    ResolvedProvider {
        name: "codemode".to_string(),
        fns,
        prelude: Some(step_prelude()),
    }
}

// ---------------------------------------------------------------------------
// Tool description
// ---------------------------------------------------------------------------

fn build_description(
    connectors: &[Arc<dyn CodemodeConnector>],
    custom_description: Option<&str>,
    connector_hints: Option<&IndexMap<String, String>>,
) -> String {
    if let Some(custom) = custom_description
        && !custom.is_empty()
    {
        return custom.to_string();
    }

    let namespaces = connectors
        .iter()
        .map(|c| {
            let name = c.name();
            let hint = connector_hints
                .and_then(|hints| hints.get(&name))
                .filter(|hint| !hint.is_empty());
            match hint {
                Some(hint) => format!("- `{name}` — {hint}"),
                None => format!("- `{name}`"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let names = connectors
        .iter()
        .map(|c| format!("`{}`", c.name()))
        .collect::<Vec<_>>()
        .join(", ");

    let lines = [
        "Execute JavaScript in a sandbox with access to connector SDKs.".to_string(),
        "".to_string(),
        "## Workflow".to_string(),
        "".to_string(),
        "1. `const matches = await codemode.search(\"short intent phrase\");`".to_string(),
        "2. `const docs = await codemode.describe(matches.results[0].path);`".to_string(),
        "3. Call the method: `await <connector>.<method>(args);`".to_string(),
        "".to_string(),
        "## Rules".to_string(),
        "".to_string(),
        format!("- The ONLY globals are {names} and `codemode` (plus standard JavaScript). There is no `host`, `fs`, `require`, `process`, or Node.js API — all I/O goes through the connectors below."),
        "- Never guess method names. If you have not used a connector in this conversation, run a discovery pass first: `codemode.search(query)` returns ranked matches across connector methods and saved snippets.".to_string(),
        "- `codemode.describe(\"connector.method\")` returns TypeScript type declarations.".to_string(),
        "- `codemode.step(name, fn)` wraps side-effectful or nondeterministic work (raw fetch, random, time) so it runs once and is replayed on resume. Use it for anything that isn't a connector call.".to_string(),
        "- Some methods require approval. The run pauses until the user approves, then resumes automatically. Write code as if the call returns normally.".to_string(),
        "- A result with `status: \"paused\"` means the run is awaiting human approval. Tell the user what is pending and wait — do NOT re-issue the code; the run resumes on its own once approved.".to_string(),
        "- All code outside connector calls and `codemode.step` must be deterministic so resume can replay it.".to_string(),
        "- Do not use `fetch` — use connector SDKs.".to_string(),
        "".to_string(),
        "## Snippets".to_string(),
        "".to_string(),
        "Snippets are saved scripts you can reuse.".to_string(),
        "- `codemode.run(\"name\", input)` runs a saved snippet. Snippets appear in `codemode.search` results.".to_string(),
        "- If a script may be saved as a snippet later, write it as `async (input) => { ... }` so it can take input.".to_string(),
        "".to_string(),
        "## Available connectors".to_string(),
        "".to_string(),
        namespaces,
    ];

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Run one pass of the code through the executor.
// ---------------------------------------------------------------------------

// Rust port: `endPass`, a closure over `ended` in the TypeScript. `status` is
// the pass status; a terminal one also fires `dispose_connectors`.
async fn end_pass(
    connectors: &[Arc<dyn CodemodeConnector>],
    execution_id: &str,
    status: PassEndStatus,
    ended: &AtomicBool,
) {
    ended.store(true, AtomicOrdering::SeqCst);
    notify_pass_end(connectors, execution_id, status).await;
    let terminal = match status {
        PassEndStatus::Paused => None,
        PassEndStatus::Completed => Some(ExecutionEndStatus::Completed),
        PassEndStatus::Error => Some(ExecutionEndStatus::Error),
        PassEndStatus::Rejected => Some(ExecutionEndStatus::Rejected),
        PassEndStatus::RolledBack => Some(ExecutionEndStatus::RolledBack),
    };
    if let Some(terminal) = terminal {
        dispose_connectors(connectors, execution_id, terminal).await;
    }
}

async fn run_pass(
    execution_id: &str,
    code: &str,
    setup: &Arc<Setup>,
    runtime: &Arc<dyn RuntimeStub>,
    executor: &Arc<dyn Executor>,
    transform_result: Option<&TransformResult>,
) -> Result<ProxyToolOutput, String> {
    let cursor = Cursor::new();
    let bindings = build_connector_bindings(setup, runtime, execution_id, &cursor);
    let platform_provider =
        create_platform_provider(setup, &bindings, runtime, executor, execution_id, &cursor);

    let connectors: Vec<Arc<dyn CodemodeConnector>> =
        setup.connectors_by_name.values().cloned().collect();

    // Every pass — paused, completed, or errored — must end with onPassEnd so
    // connectors can release per-pass resources (sockets, leases). On terminal
    // outcomes, disposeExecution follows. `ended` makes the finally a safety net
    // for crashes inside this function itself (e.g. a facet RPC failure), not a
    // double-fire.
    let ended = AtomicBool::new(false);

    // Rust port: the `try { ... } finally { ... }` is this block followed by
    // the `ended` check: every `?` inside leaves the block with an `Err`, and
    // the check below still runs.
    let outcome: Result<ProxyToolOutput, String> = async {
        let run = run_code(
            code,
            executor.as_ref(),
            vec![platform_provider],
            Some(bindings),
        )
        .await;

        // The facet status is the source of truth: a pause (approval or
        // divergence) records itself there before aborting the run. The
        // PAUSE_SENTINEL only stops the sandbox; it is never the deciding signal
        // here.
        let execution = runtime.get_execution(execution_id).await?;
        // The durable log as it stands at the end of this pass — every connector
        // call and step, with args, results and approval state. Echoed on the
        // output so UIs can render an audit trail without a separate
        // getExecution round trip.
        let calls = execution.as_ref().map(|e| e.log.clone());
        let status = execution.as_ref().map(|e| e.status);
        if status == Some(ExecutionStatus::Paused) {
            // Not terminal — the run may resume, so per-execution connector
            // resources stay open. Per-pass resources are still released.
            end_pass(&connectors, execution_id, PassEndStatus::Paused, &ended).await;
            return Ok(ProxyToolOutput::Paused {
                execution_id: execution_id.to_string(),
                pending: runtime.list_pending(Some(execution_id)).await?,
                calls,
            });
        }
        if status == Some(ExecutionStatus::Error) {
            // A replay divergence (or an in-run durable-log failure), already
            // recorded on the execution by the facet.
            end_pass(&connectors, execution_id, PassEndStatus::Error, &ended).await;
            return Ok(ProxyToolOutput::Error {
                execution_id: execution_id.to_string(),
                error: execution
                    .and_then(|e| e.error)
                    .unwrap_or_else(|| "Codemode execution failed".to_string()),
                logs: None,
                calls,
            });
        }

        let output = match run {
            Ok(output) => output,
            Err(raw) => {
                let message = with_globals_hint(&raw, setup);
                runtime.fail(execution_id, &message, None).await?;
                end_pass(&connectors, execution_id, PassEndStatus::Error, &ended).await;
                return Ok(ProxyToolOutput::Error {
                    execution_id: execution_id.to_string(),
                    error: message,
                    logs: None,
                    calls,
                });
            }
        };

        runtime
            .complete(execution_id, output.result.as_ref(), output.logs.as_deref())
            .await?;
        end_pass(&connectors, execution_id, PassEndStatus::Completed, &ended).await;
        Ok(ProxyToolOutput::Completed {
            execution_id: execution_id.to_string(),
            result: apply_transform(transform_result, output.result).await,
            logs: output.logs,
            calls,
        })
    }
    .await;

    if !ended.load(AtomicOrdering::SeqCst) {
        // Something inside runPass itself threw before any labeled exit — make
        // sure connectors still hear about the pass ending.
        end_pass(&connectors, execution_id, PassEndStatus::Error, &ended).await;
    }
    outcome
}

/// A sandbox `ReferenceError` usually means the model invented a global (e.g.
/// `host.writeFile(...)`). Append the real globals so the retry is informed
/// instead of another guess.
fn with_globals_hint(message: &str, setup: &Setup) -> String {
    if !contains_is_not_defined(message) {
        return message.to_string();
    }
    let mut names: Vec<&str> = setup
        .connectors_by_name
        .keys()
        .map(String::as_str)
        .collect();
    names.push("codemode");
    format!(
        "{message} (the only globals available in the sandbox are: {})",
        names.join(", ")
    )
}

// Rust port: `/\bis not defined\b/.test(message)`, by hand. `\b` sits between
// a word character (`[A-Za-z0-9_]`) and a non-word one or an end of the
// string; the phrase starts and ends with a word character, so the character
// before it and the one after it must not be a word character. Every
// occurrence is checked, not only the first.
fn contains_is_not_defined(message: &str) -> bool {
    const PHRASE: &str = "is not defined";
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    message.match_indices(PHRASE).any(|(start, _)| {
        let before = message[..start].chars().next_back();
        let after = message[start + PHRASE.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// Apply the result transform, defending against a buggy transform: the run has
/// already completed and its resources are disposed, so a throwing transform
/// must not turn a successful run into a thrown tool error. Fall back to the raw
/// result (and warn) instead.
async fn apply_transform(
    transform_result: Option<&TransformResult>,
    result: Option<Value>,
) -> Option<Value> {
    let Some(transform_result) = transform_result else {
        return result;
    };
    match transform_result(result.clone()).await {
        Ok(transformed) => transformed,
        Err(err) => {
            eprintln!("codemode: transformResult threw; returning the raw result. {err}");
            result
        }
    }
}

// ---------------------------------------------------------------------------
// createProxyTool
// ---------------------------------------------------------------------------

// Rust port: the AI SDK tool object is a struct. `description` and
// `input_schema` are its fields; `execute` and `to_model_output` are its
// methods. `execute`'s `options` argument (the AI SDK's call options) is not
// ported, and `to_model_output` takes the output alone (the SDK passes
// `{ output }`). The state `createProxyTool` closes over lives in private
// fields.
pub struct CodemodeTool {
    pub description: String,
    pub input_schema: ProxyToolInputSchema,
    connectors: Vec<Arc<dyn CodemodeConnector>>,
    executor: Arc<dyn Executor>,
    runtime: Arc<dyn RuntimeStub>,
    max_executions: Option<i64>,
    transform_result: Option<TransformResult>,
    setup: OnceCell<Result<Arc<Setup>, String>>,
}

/// Structural twin of the AI SDK's `JSONValue`; the root entry must not import `ai`.
// Rust port: that is `serde_json::Value`. The model-facing wrapper:
// `{ "type": "json", "value": ... }`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelOutput {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub value: Value,
}

impl CodemodeTool {
    /// Run the code. A thrown error is `Err`; execution errors are returned
    /// as an `error` output (see `ProxyToolOutput`).
    pub async fn execute(&self, input: ProxyToolInput) -> Result<ProxyToolOutput, String> {
        let code = input.code;
        // Validate size host-side (the facet's own guard would surface as a
        // cross-worker unhandled rejection) and return a model-actionable
        // tool result instead of breaking the agent loop.
        let code_length = utf16_len(&code);
        if code_length > MAX_DURABLE_VALUE_BYTES {
            return Ok(ProxyToolOutput::Error {
                execution_id: String::new(),
                error: too_large_message("The execution code", code_length),
                logs: None,
                calls: None,
            });
        }
        // `setupPromise ??= loadSetup(connectors)`: a failure is cached too.
        let setup = self
            .setup
            .get_or_init(|| async { load_setup(&self.connectors).await.map(Arc::new) })
            .await
            .clone()?;
        let execution_id = self
            .runtime
            .begin(
                &code,
                Some(BeginOptions {
                    max_executions: self.max_executions,
                    connectors: Some(self.connectors.iter().map(|c| c.name()).collect()),
                }),
            )
            .await?;
        run_pass(
            &execution_id,
            &code,
            &setup,
            &self.runtime,
            &self.executor,
            self.transform_result.as_ref(),
        )
        .await
    }

    /// The AI SDK model-facing projection of the output: everything but `calls`.
    /// The full output (with the durable call log) stays on the persisted tool
    /// part for UIs; the model sees the transformed `result`, `logs`, `pending`
    /// or `error`. Without this the raw call log — every connector call's args
    /// and result — would ride along uncapped and defeat `transformResult`.
    pub fn to_model_output(output: &Value) -> ModelOutput {
        to_model_output(output)
    }
}

/// Project a tool output for the model: drop the audit-only `calls` log and
/// bound the sandbox `logs` the same way `truncateResult` bounds a result.
/// Never throws — a completed run must not fail at model assembly because its
/// value carried a BigInt or a cycle.
// Rust port: the output is a `Value` (a serialized `ProxyToolOutput`), and
// the remaining keys keep their order.
fn to_model_output(output: &Value) -> ModelOutput {
    let Some(object) = output.as_object() else {
        return ModelOutput {
            kind: "json",
            value: to_json_value(output),
        };
    };
    let mut rest = Map::new();
    for (key, value) in object {
        if key == "calls" {
            continue;
        }
        if key == "logs" && value.is_array() {
            rest.insert(key.clone(), truncate_result(value, None).into_owned());
        } else {
            rest.insert(key.clone(), value.clone());
        }
    }
    ModelOutput {
        kind: "json",
        value: to_json_value(&Value::Object(rest)),
    }
}

// Rust port: `JSON.stringify` with a replacer that turns a BigInt into its
// digits. A `Value` is already JSON; `json_view` maps the BigInt envelope to
// its digits at any depth, and shows a `Uint8Array` as an index-keyed object
// and an `ArrayBuffer` as `{}`, as `JSON.stringify` does for the real values.
// A `Value` holds no cycle, and a BigInt has a replacer here, so `json_view`
// cannot fail; the TypeScript's `catch` mapping to `{ error }` is kept anyway.
fn to_json_value(value: &Value) -> Value {
    let digits = |digits: &str| Value::String(digits.to_string());
    match json_view(value, Some(&digits)) {
        Ok(view) => view,
        Err(message) => json!({
            "error": format!("Result could not be serialized for the model: {message}")
        }),
    }
}

pub fn create_proxy_tool(options: CreateProxyToolOptions) -> Result<CodemodeTool, String> {
    let connectors = options.connectors;
    validate_connector_names(&connectors)?;

    // Spawn the runtime facet on the agent DO, keyed by the runtime name. The
    // connector set is data, not identity: each execution/snippet records the
    // connector names it needs, and resume/snippet-run verifies they are still
    // configured — so a runtime can gain or lose connectors without forking its
    // history.
    let runtime = get_runtime(&options.ctx, options.name.as_deref())?;

    Ok(CodemodeTool {
        description: build_description(
            &connectors,
            options.description.as_deref(),
            options.connector_hints.as_ref(),
        ),
        input_schema: PROXY_SCHEMA,
        connectors,
        executor: options.executor,
        runtime,
        max_executions: options.max_executions,
        transform_result: options.transform_result,
        setup: OnceCell::new(),
    })
}

// ---------------------------------------------------------------------------
// Shared facet handle
// ---------------------------------------------------------------------------

/// Default runtime name when none is given.
const DEFAULT_RUNTIME_NAME: &str = "default";

/// The facet is keyed by an explicit runtime *name* (default `"default"`), not
/// by the connector set: a runtime keeps its executions and snippets when
/// connectors are added or removed. Staleness is handled as data instead —
/// every execution and snippet records the connector names it needs, and
/// resume/snippet-run verifies they are present, failing with a clear error
/// when one is missing.
// Rust port: `/^[a-zA-Z0-9_.-]+$/` is written by hand: one or more ASCII
// letters, digits, `_`, `.` or `-`. (`$` without the `m` flag matches only at
// the very end, so a trailing newline fails, as it does here.)
fn runtime_facet_name(name: Option<&str>) -> Result<String, String> {
    let name = name.unwrap_or(DEFAULT_RUNTIME_NAME);
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !valid {
        return Err(format!(
            "Invalid codemode runtime name \"{name}\" — use letters, digits, \
             \"_\", \"-\" or \".\""
        ));
    }
    Ok(format!("codemode:{name}"))
}

// Rust port: stands in for the parent `DurableObjectState`'s `ctx.facets` (a
// facet gets an isolated database). One facet is one `CodemodeRuntime`, made
// the first time its name is asked for and then kept, so one name always
// gives the same runtime.
enum FacetSource {
    /// One SQLite file per facet, `<dir>/codemode-<name>.sqlite`.
    Directory(PathBuf),
    /// One in-memory database per facet name, for the host's life.
    InMemory,
    /// Every name gets this stub (the tests' `createMockCtx(runtimeStub)`).
    Fixed(Arc<dyn RuntimeStub>),
}

// Rust port: the `ctx.exports.CodemodeRuntime` check in `getRuntime` is not
// ported: ptc has no Worker entry to export a class from, so `FacetHost` always
// knows how to make the runtime. Its message, for the record: "CodemodeRuntime
// is not exported from this Worker entry. Add the @cloudflare/codemode/vite
// plugin to your Vite config, or manually export { CodemodeRuntime } from
// "@cloudflare/codemode"."
pub struct FacetHost {
    source: FacetSource,
    facets: Mutex<HashMap<String, Arc<dyn RuntimeStub>>>,
}

impl FacetHost {
    fn new(source: FacetSource) -> Self {
        FacetHost {
            source,
            facets: Mutex::new(HashMap::new()),
        }
    }

    /// A host that keeps each facet in `<path>/codemode-<name>.sqlite`. The
    /// directory is created the first time a facet is opened.
    pub fn directory(path: impl Into<PathBuf>) -> Self {
        Self::new(FacetSource::Directory(path.into()))
    }

    /// A host that keeps each facet in its own in-memory database, for as long
    /// as the host lives.
    pub fn in_memory() -> Self {
        Self::new(FacetSource::InMemory)
    }

    /// A host whose every facet name is the given stub.
    pub fn with_runtime(runtime: Arc<dyn RuntimeStub>) -> Self {
        Self::new(FacetSource::Fixed(runtime))
    }

    // `ctx.facets.get(facetName, init)`: the cached runtime, or a new one.
    fn facet(&self, facet_name: &str) -> Result<Arc<dyn RuntimeStub>, String> {
        let mut facets = self.facets.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = facets.get(facet_name) {
            return Ok(Arc::clone(runtime));
        }
        let runtime: Arc<dyn RuntimeStub> = match &self.source {
            FacetSource::Fixed(runtime) => Arc::clone(runtime),
            FacetSource::InMemory => {
                Arc::new(CodemodeRuntime::open_in_memory()?) as Arc<dyn RuntimeStub>
            }
            FacetSource::Directory(dir) => {
                std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
                // The facet name is `codemode:<name>` and a runtime name has
                // no `:`, so this file name maps one-to-one.
                let file = format!("{}.sqlite", facet_name.replacen(':', "-", 1));
                Arc::new(CodemodeRuntime::open(&dir.join(file))?) as Arc<dyn RuntimeStub>
            }
        };
        facets.insert(facet_name.to_string(), Arc::clone(&runtime));
        Ok(runtime)
    }
}

fn get_runtime(ctx: &FacetHost, name: Option<&str>) -> Result<Arc<dyn RuntimeStub>, String> {
    ctx.facet(&runtime_facet_name(name)?)
}

/// Internal: the runtime handle uses this to reach the facet. Not public API.
pub fn get_codemode_runtime(
    ctx: &FacetHost,
    name: Option<&str>,
) -> Result<Arc<dyn RuntimeStub>, String> {
    get_runtime(ctx, name)
}

// ---------------------------------------------------------------------------
// Resume — approve a pending action and continue via replay
// ---------------------------------------------------------------------------

pub struct ResumeCodemodeOptions {
    pub ctx: Arc<FacetHost>,
    pub connectors: Vec<Arc<dyn CodemodeConnector>>,
    pub executor: Arc<dyn Executor>,
    /// Runtime name (facet identity). Defaults to `"default"`.
    pub name: Option<String>,
    /// Execution id to resume.
    pub execution_id: String,
    pub max_executions: Option<i64>,
    /// Optionally reshape the model-facing result (e.g. truncate).
    pub transform_result: Option<TransformResult>,
}

/// Connectors an execution/snippet recorded but the runtime no longer has.
fn missing_connectors(required: Option<&[String]>, available: &HashSet<String>) -> Vec<String> {
    required
        .unwrap_or(&[])
        .iter()
        .filter(|name| !available.contains(*name))
        .cloned()
        .collect()
}

// `missing.map((m) => `"${m}"`).join(", ")`.
fn quoted_list(names: &[String]) -> String {
    names
        .iter()
        .map(|m| format!("\"{m}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Approve a pending action and continue the paused execution. Re-runs the
/// stored code; the runtime replays the log up to the approved action, runs it
/// for real, and proceeds to the next pause or completion.
pub async fn resume_codemode(options: ResumeCodemodeOptions) -> Result<ProxyToolOutput, String> {
    let runtime = get_runtime(&options.ctx, options.name.as_deref())?;

    let setup = Arc::new(load_setup(&options.connectors).await?);

    // The execution recorded the connector set it started with. Refuse to
    // resume when a required connector is no longer configured — replaying its
    // logged calls would fail confusingly partway through otherwise.
    let existing = runtime.get_execution(&options.execution_id).await?;
    if let Some(existing) = &existing {
        let available: HashSet<String> = setup.connectors_by_name.keys().cloned().collect();
        let missing = missing_connectors(existing.connectors.as_deref(), &available);
        if !missing.is_empty() {
            return Ok(ProxyToolOutput::Error {
                execution_id: options.execution_id.clone(),
                error: format!(
                    "Execution \"{}\" requires connector(s) {} that are not \
                     configured on this runtime.",
                    options.execution_id,
                    quoted_list(&missing)
                ),
                logs: None,
                calls: None,
            });
        }
    }

    let Some(execution) = runtime.resume(&options.execution_id).await? else {
        // resume() returns null both when the run is missing and when it isn't
        // paused. Distinguish the two so a caller can't silently revive a terminal
        // run (which would re-offer rejected actions or re-apply rolled-back work).
        // Surface this as an error *outcome* (not a throw) to match the divergence/
        // pause paths — the agent loop stays unbroken and nothing is re-executed.
        let error = match &existing {
            // Rust port: the status as the TypeScript prints it (`rolled_back`).
            Some(existing) => format!(
                "Execution \"{}\" is not paused (status: {}); only a paused run can be approved.",
                options.execution_id,
                status_text(existing.status)
            ),
            None => format!("No execution \"{}\" to resume.", options.execution_id),
        };
        return Ok(ProxyToolOutput::Error {
            execution_id: options.execution_id.clone(),
            error,
            logs: None,
            calls: None,
        });
    };

    run_pass(
        &execution.id,
        &execution.code,
        &setup,
        &runtime,
        &options.executor,
        options.transform_result.as_ref(),
    )
    .await
}

// The execution status as its string form.
fn status_text(status: ExecutionStatus) -> String {
    match serde_json::to_value(status) {
        Ok(Value::String(text)) => text,
        _ => format!("{status:?}"),
    }
}

// ---------------------------------------------------------------------------
// Reject — reject a pending action, ending the execution
// ---------------------------------------------------------------------------

// Rust port: the TypeScript takes an inline options object.
pub struct RejectCodemodeOptions {
    pub ctx: Arc<FacetHost>,
    pub connectors: Vec<Arc<dyn CodemodeConnector>>,
    pub name: Option<String>,
    pub seq: i64,
    pub execution_id: String,
}

/// Returns whether the reject actually terminated the run — `false` when the
/// seq was no longer pending (already approved, rejected elsewhere, or
/// expired). Callers MUST check this before reporting the run as rejected:
/// approve and reject can interleave across the facet RPC await, and a no-op
/// reject means the action may have executed.
pub async fn reject_codemode(options: RejectCodemodeOptions) -> Result<bool, String> {
    let terminated = get_runtime(&options.ctx, options.name.as_deref())?
        .reject(options.seq, &options.execution_id)
        .await?;
    // Only dispose if the reject actually ended the run. A stale/duplicate reject
    // (seq no longer pending) is a no-op, and the run may still be live and
    // resumable — tearing its resources down would break the next resume.
    if terminated {
        dispose_connectors(
            &options.connectors,
            &options.execution_id,
            ExecutionEndStatus::Rejected,
        )
        .await;
    }
    Ok(terminated)
}

// ---------------------------------------------------------------------------
// Pending — list actions awaiting approval, for approval UIs
// ---------------------------------------------------------------------------

// Rust port: the TypeScript takes an inline options object.
pub struct PendingCodemodeOptions {
    pub ctx: Arc<FacetHost>,
    pub name: Option<String>,
    pub execution_id: Option<String>,
}

pub async fn pending_codemode(
    options: PendingCodemodeOptions,
) -> Result<Vec<PendingAction>, String> {
    get_runtime(&options.ctx, options.name.as_deref())?
        .list_pending(options.execution_id.as_deref())
        .await
}

// ---------------------------------------------------------------------------
// Expiry — reclaim paused runs nobody ever approved
// ---------------------------------------------------------------------------

// Rust port: the TypeScript takes an inline options object.
pub struct ExpireCodemodeOptions {
    pub ctx: Arc<FacetHost>,
    pub connectors: Vec<Arc<dyn CodemodeConnector>>,
    pub name: Option<String>,
    /// Expire paused runs whose last state change is older than this.
    pub max_age_ms: Option<i64>,
}

/// Expire paused (awaiting-approval) executions idle past `maxAgeMs`, marking
/// them rejected and firing each connector's `disposeExecution` so
/// per-execution resources (e.g. browser sessions) are reclaimed. Paused runs
/// are deliberately exempt from retention pruning, so without this a
/// never-answered approval would live forever. Returns the expired ids.
/// Designed to be called from a recurring alarm/scheduled task.
pub async fn expire_codemode(options: ExpireCodemodeOptions) -> Result<Vec<String>, String> {
    let expired = get_runtime(&options.ctx, options.name.as_deref())?
        .expire_paused(options.max_age_ms)
        .await?;
    for execution_id in &expired {
        dispose_connectors(
            &options.connectors,
            execution_id,
            ExecutionEndStatus::Rejected,
        )
        .await;
    }
    Ok(expired)
}

// ---------------------------------------------------------------------------
// Rollback — revert applied actions in reverse order
// ---------------------------------------------------------------------------

// Rust port: the TypeScript takes an inline options object.
pub struct RollbackCodemodeOptions {
    pub ctx: Arc<FacetHost>,
    pub connectors: Vec<Arc<dyn CodemodeConnector>>,
    pub name: Option<String>,
    pub execution_id: String,
}

pub async fn rollback_codemode(options: RollbackCodemodeOptions) -> Result<(), String> {
    let runtime = get_runtime(&options.ctx, options.name.as_deref())?;

    let by_name: HashMap<String, &Arc<dyn CodemodeConnector>> =
        options.connectors.iter().map(|c| (c.name(), c)).collect();
    let actions = runtime.actions_to_revert(&options.execution_id).await?;

    // Attempt every revert, in reverse order, even if some fail — a failing
    // compensation must not strand the actions after it as un-reverted. Failures
    // are collected and surfaced after the whole pass rather than aborting it.
    let mut reverted: usize = 0;
    let mut failures: Vec<String> = Vec::new();
    for action in actions {
        let Some(connector) = by_name.get(&action.connector) else {
            continue;
        };
        // Rust port: the `try` covers the revert and `markReverted`, so an
        // error from either is collected.
        let attempt: Result<bool, String> = async {
            // revertAction no-ops (returns false) for reads / tools without a revert.
            let did_revert = connector
                .revert_action(
                    &action.method,
                    action.args.clone(),
                    action.result.clone(),
                    Some(ToolExecuteContext {
                        execution_id: options.execution_id.clone(),
                    }),
                )
                .await?;
            if did_revert {
                runtime
                    .mark_reverted(action.seq, &options.execution_id)
                    .await?;
            }
            Ok(did_revert)
        }
        .await;
        match attempt {
            Ok(true) => reverted += 1,
            Ok(false) => {}
            Err(message) => {
                failures.push(format!("{}.{}: {message}", action.connector, action.method))
            }
        }
    }

    // Reflect the rollback in the execution status so the audit trail doesn't
    // keep showing "completed" after the run's effects were undone.
    if reverted > 0 {
        runtime.mark_rolled_back(&options.execution_id).await?;
        // Rolling back is terminal — dispose per-execution connector resources.
        dispose_connectors(
            &options.connectors,
            &options.execution_id,
            ExecutionEndStatus::RolledBack,
        )
        .await;
    }

    if !failures.is_empty() {
        return Err(format!(
            "Rollback reverted {reverted} action(s) but {} failed: {}",
            failures.len(),
            failures.join("; ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::base::{ConnectorState, connector_execute};
    use crate::connectors::{ConnectorTool, ConnectorTools};
    use crate::executor::{QuickJsExecutor, QuickJsExecutorOptions};
    use crate::runtime::{ExecutionStatus, ToolLogEntryState};

    // Rust port: extra tests (not in proxy-tool.test.ts)

    /// What a `TestConnector`'s `revert_action` does for a method.
    #[derive(Clone)]
    enum Revert {
        Yes,
        No,
        Fail(&'static str),
    }

    /// A connector that records its lifecycle hooks and reverts as told.
    struct TestConnector {
        name: String,
        state: ConnectorState,
        events: Arc<Mutex<Vec<String>>>,
        panic_in_dispose: bool,
        reverts: HashMap<String, Revert>,
        tools: ConnectorTools,
    }

    impl TestConnector {
        fn new(name: &str, events: &Arc<Mutex<Vec<String>>>) -> Self {
            TestConnector {
                name: name.to_string(),
                state: ConnectorState::default(),
                events: Arc::clone(events),
                panic_in_dispose: false,
                reverts: HashMap::new(),
                tools: ConnectorTools::new(),
            }
        }

        fn with_tool(mut self, name: &str, tool: ConnectorTool) -> Self {
            self.tools.insert(name.to_string(), tool);
            self
        }

        fn panicking(mut self) -> Self {
            self.panic_in_dispose = true;
            self
        }

        fn reverting(mut self, method: &str, revert: Revert) -> Self {
            self.reverts.insert(method.to_string(), revert);
            self
        }

        fn arc(self) -> Arc<dyn CodemodeConnector> {
            Arc::new(self)
        }
    }

    impl CodemodeConnector for TestConnector {
        fn name(&self) -> String {
            self.name.clone()
        }
        fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
            let tools = self.tools.clone();
            Box::pin(async move { Ok(tools) })
        }
        fn on_pass_end(&self, execution_id: &str, status: PassEndStatus) -> BoxFuture<'_, ()> {
            let execution_id = execution_id.to_string();
            Box::pin(async move {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("pass_end {} {execution_id} {status:?}", self.name));
            })
        }
        fn state(&self) -> &ConnectorState {
            &self.state
        }
        fn revert_action(
            &self,
            method: &str,
            _args: Option<Value>,
            _result: Option<Value>,
            ctx: Option<ToolExecuteContext>,
        ) -> BoxFuture<'_, Result<bool, String>> {
            let method = method.to_string();
            Box::pin(async move {
                let execution_id = ctx.map(|c| c.execution_id).unwrap_or_default();
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("revert {}.{method} {execution_id}", self.name));
                match self.reverts.get(&method) {
                    Some(Revert::Yes) => Ok(true),
                    Some(Revert::Fail(message)) => Err((*message).to_string()),
                    Some(Revert::No) | None => Ok(false),
                }
            })
        }
        fn dispose_execution(
            &self,
            execution_id: &str,
            status: ExecutionEndStatus,
        ) -> BoxFuture<'_, ()> {
            let execution_id = execution_id.to_string();
            Box::pin(async move {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("dispose {} {execution_id} {status:?}", self.name));
                if self.panic_in_dispose {
                    panic!("dispose hook panicked");
                }
            })
        }
    }

    fn events() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn recorded(events: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        events.lock().unwrap().clone()
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    /// A unique scratch directory path (not created).
    fn scratch_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ptc-proxy-tool-test-{}-{tag}", std::process::id()))
    }

    mod validate_connector_names {
        use super::*;

        #[test]
        fn rejects_the_reserved_name() {
            let ev = events();
            let connectors = [TestConnector::new("codemode", &ev).arc()];
            assert_eq!(
                validate_connector_names(&connectors),
                Err(
                    "Connector name \"codemode\" is reserved for the codemode platform SDK."
                        .to_string()
                )
            );
        }

        #[test]
        fn rejects_a_duplicate_name() {
            let ev = events();
            let connectors = [
                TestConnector::new("a", &ev).arc(),
                TestConnector::new("b", &ev).arc(),
                TestConnector::new("a", &ev).arc(),
            ];
            assert_eq!(
                validate_connector_names(&connectors),
                Err(
                    "Duplicate connector name \"a\" — each connector needs a unique \
                     namespace (pass a distinct `name` option)."
                        .to_string()
                )
            );
        }

        #[test]
        fn accepts_unique_names_and_none() {
            let ev = events();
            let connectors = [
                TestConnector::new("a", &ev).arc(),
                TestConnector::new("b", &ev).arc(),
            ];
            assert_eq!(validate_connector_names(&connectors), Ok(()));
            assert_eq!(validate_connector_names(&[]), Ok(()));
        }
    }

    mod runtime_facet_name {
        use super::*;

        #[test]
        fn defaults_to_default() {
            assert_eq!(runtime_facet_name(None), Ok("codemode:default".to_string()));
            assert_eq!(DEFAULT_RUNTIME_NAME, "default");
        }

        #[test]
        fn accepts_letters_digits_underscore_dot_and_hyphen() {
            for name in ["a", "Prod_1", "a.b-c", "0", "-", "."] {
                assert_eq!(
                    runtime_facet_name(Some(name)),
                    Ok(format!("codemode:{name}")),
                    "{name}"
                );
            }
        }

        #[test]
        fn rejects_anything_else_with_the_exact_message() {
            for name in ["", "a b", "a/b", "é", "a\n", "a:b"] {
                assert_eq!(
                    runtime_facet_name(Some(name)),
                    Err(format!(
                        "Invalid codemode runtime name \"{name}\" — use letters, digits, \
                         \"_\", \"-\" or \".\""
                    )),
                    "{name:?}"
                );
            }
        }
    }

    mod facet_host {
        use super::*;

        #[tokio::test]
        async fn the_same_name_gives_the_same_runtime() {
            let host = FacetHost::in_memory();
            let a = get_runtime(&host, Some("x")).unwrap();
            let b = get_runtime(&host, Some("x")).unwrap();
            assert!(Arc::ptr_eq(&a, &b));
            let default_a = get_runtime(&host, None).unwrap();
            let default_b = get_codemode_runtime(&host, Some("default")).unwrap();
            assert!(Arc::ptr_eq(&default_a, &default_b));
        }

        #[tokio::test]
        async fn two_names_are_separate() {
            let host = FacetHost::in_memory();
            let a = get_runtime(&host, Some("a")).unwrap();
            let b = get_runtime(&host, Some("b")).unwrap();
            assert!(!Arc::ptr_eq(&a, &b));
            let id = a.begin("code", None).await.unwrap();
            assert!(a.get_execution(&id).await.unwrap().is_some());
            assert!(b.get_execution(&id).await.unwrap().is_none());
        }

        #[tokio::test]
        async fn an_invalid_name_is_an_error() {
            let host = FacetHost::in_memory();
            let err = get_runtime(&host, Some("a b")).err().unwrap();
            assert!(err.starts_with("Invalid codemode runtime name \"a b\""));
        }

        #[tokio::test]
        async fn a_directory_host_writes_one_file_per_name_and_is_reopenable() {
            let dir = scratch_dir("dir").join("nested");
            let id = {
                let host = FacetHost::directory(&dir);
                let rt = get_runtime(&host, Some("mine")).unwrap();
                rt.begin("code", None).await.unwrap()
            };
            assert!(dir.join("codemode-mine.sqlite").exists());
            let second = FacetHost::directory(&dir);
            let rt = get_runtime(&second, Some("mine")).unwrap();
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.code, "code");
            // Another name is another file, with its own history.
            let other = get_runtime(&second, Some("other")).unwrap();
            assert!(other.get_execution(&id).await.unwrap().is_none());
            assert!(dir.join("codemode-other.sqlite").exists());
            drop((rt, other, second));
            let _ = std::fs::remove_dir_all(dir.parent().unwrap());
        }

        #[tokio::test]
        async fn with_runtime_returns_the_given_stub() {
            let stub: Arc<dyn RuntimeStub> = Arc::new(CodemodeRuntime::open_in_memory().unwrap());
            let host = FacetHost::with_runtime(Arc::clone(&stub));
            assert!(Arc::ptr_eq(&stub, &get_runtime(&host, None).unwrap()));
            assert!(Arc::ptr_eq(
                &stub,
                &get_runtime(&host, Some("any")).unwrap()
            ));
        }
    }

    mod runtime_stub {
        use super::*;

        #[tokio::test]
        async fn delegates_to_the_runtime() {
            let stub: Arc<dyn RuntimeStub> = Arc::new(CodemodeRuntime::open_in_memory().unwrap());
            let id = stub.begin("code", None).await.unwrap();
            let decision = stub
                .decide(&id, 0, "c", "m", Some(&json!({"a": 1})), false, false)
                .await
                .unwrap();
            assert_eq!(decision, ToolDecision::Execute { seq: 0 });
            stub.record_result(&id, 0, Some(&json!(7))).await.unwrap();
            stub.complete(&id, Some(&json!("done")), Some(&["log".to_string()]))
                .await
                .unwrap();
            let state = stub.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Completed);
            assert_eq!(state.result, Some(json!("done")));
            assert_eq!(stub.list_executions(None).await.unwrap().len(), 1);
            assert_eq!(stub.list_pending(None).await, Ok(vec![]));
            assert_eq!(stub.get_snippet("none").await, Ok(None));
            assert_eq!(stub.delete_execution(&id).await, Ok(true));
        }
    }

    mod dispose_connectors {
        use super::*;

        #[tokio::test]
        async fn runs_every_hook_even_when_one_panics() {
            let ev = events();
            let connectors = [
                TestConnector::new("a", &ev).arc(),
                TestConnector::new("b", &ev).panicking().arc(),
                TestConnector::new("c", &ev).arc(),
            ];
            dispose_connectors(&connectors, "e1", ExecutionEndStatus::Completed).await;
            assert_eq!(
                sorted(recorded(&ev)),
                vec![
                    "dispose a e1 Completed".to_string(),
                    "dispose b e1 Completed".to_string(),
                    "dispose c e1 Completed".to_string(),
                ]
            );
        }

        #[tokio::test]
        async fn does_nothing_with_no_connectors() {
            dispose_connectors(&[], "e1", ExecutionEndStatus::Error).await;
        }
    }

    /// A paused run in `rt`: an applied read at seq 0, an approval call at seq 1.
    async fn paused_run(rt: &Arc<dyn RuntimeStub>) -> String {
        let id = rt.begin("code", None).await.unwrap();
        rt.decide(&id, 0, "a", "read", None, false, false)
            .await
            .unwrap();
        rt.record_result(&id, 0, Some(&json!(1))).await.unwrap();
        let decision = rt
            .decide(&id, 1, "a", "write", None, true, false)
            .await
            .unwrap();
        assert_eq!(decision, ToolDecision::Pause { seq: 1 });
        id
    }

    mod reject_codemode {
        use super::*;

        fn options(
            host: &Arc<FacetHost>,
            connectors: Vec<Arc<dyn CodemodeConnector>>,
            seq: i64,
            id: &str,
        ) -> RejectCodemodeOptions {
            RejectCodemodeOptions {
                ctx: Arc::clone(host),
                connectors,
                name: None,
                seq,
                execution_id: id.to_string(),
            }
        }

        #[tokio::test]
        async fn disposes_with_rejected_only_when_the_reject_ended_the_run() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let id = paused_run(&rt).await;
            let ev = events();
            let make = || {
                vec![
                    TestConnector::new("a", &ev).arc(),
                    TestConnector::new("b", &ev).arc(),
                ]
            };

            // Not the pending seq: a no-op, so nothing is disposed.
            assert_eq!(
                reject_codemode(options(&host, make(), 0, &id)).await,
                Ok(false)
            );
            assert_eq!(recorded(&ev), Vec::<String>::new());

            assert_eq!(
                reject_codemode(options(&host, make(), 1, &id)).await,
                Ok(true)
            );
            assert_eq!(
                sorted(recorded(&ev)),
                vec![
                    format!("dispose a {id} Rejected"),
                    format!("dispose b {id} Rejected"),
                ]
            );
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Rejected);

            // A stale reject of the same seq doesn't dispose again.
            assert_eq!(
                reject_codemode(options(&host, make(), 1, &id)).await,
                Ok(false)
            );
            assert_eq!(recorded(&ev).len(), 2);
        }

        #[tokio::test]
        async fn an_invalid_runtime_name_is_an_error() {
            let host = Arc::new(FacetHost::in_memory());
            let mut opts = options(&host, vec![], 0, "x");
            opts.name = Some("bad name".to_string());
            assert!(reject_codemode(opts).await.is_err());
        }
    }

    mod pending_codemode {
        use super::*;

        #[tokio::test]
        async fn lists_the_pending_actions() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, Some("n")).unwrap();
            let id = paused_run(&rt).await;
            let list = |execution_id: Option<String>| {
                pending_codemode(PendingCodemodeOptions {
                    ctx: Arc::clone(&host),
                    name: Some("n".to_string()),
                    execution_id,
                })
            };
            let all = list(None).await.unwrap();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].execution_id, id);
            assert_eq!(all[0].seq, 1);
            assert_eq!(all[0].method, "write");
            assert_eq!(list(Some(id.clone())).await.unwrap(), all);
            assert_eq!(list(Some("other".to_string())).await, Ok(vec![]));
        }
    }

    mod expire_codemode {
        use super::*;

        #[tokio::test]
        async fn disposes_each_expired_id_with_rejected() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let first = paused_run(&rt).await;
            let second = paused_run(&rt).await;
            let ev = events();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            let expired = expire_codemode(ExpireCodemodeOptions {
                ctx: Arc::clone(&host),
                connectors: vec![TestConnector::new("a", &ev).arc()],
                name: None,
                max_age_ms: Some(0),
            })
            .await
            .unwrap();
            assert_eq!(
                sorted(expired.clone()),
                sorted(vec![first.clone(), second.clone()])
            );
            assert_eq!(
                sorted(recorded(&ev)),
                sorted(vec![
                    format!("dispose a {first} Rejected"),
                    format!("dispose a {second} Rejected"),
                ])
            );
        }

        #[tokio::test]
        async fn expires_nothing_when_nothing_is_stale() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            paused_run(&rt).await;
            let ev = events();
            let expired = expire_codemode(ExpireCodemodeOptions {
                ctx: Arc::clone(&host),
                connectors: vec![TestConnector::new("a", &ev).arc()],
                name: None,
                max_age_ms: None,
            })
            .await
            .unwrap();
            assert_eq!(expired, Vec::<String>::new());
            assert_eq!(recorded(&ev), Vec::<String>::new());
        }
    }

    mod rollback_codemode {
        use super::*;

        /// A completed run with applied calls, one per `(connector, method)`.
        async fn applied_run(rt: &Arc<dyn RuntimeStub>, calls: &[(&str, &str)]) -> String {
            let id = rt.begin("code", None).await.unwrap();
            for (seq, (connector, method)) in calls.iter().enumerate() {
                let seq = seq as i64;
                rt.decide(&id, seq, connector, method, None, false, false)
                    .await
                    .unwrap();
                rt.record_result(&id, seq, Some(&json!(seq))).await.unwrap();
            }
            rt.complete(&id, Some(&json!(null)), None).await.unwrap();
            id
        }

        fn options(
            host: &Arc<FacetHost>,
            connectors: Vec<Arc<dyn CodemodeConnector>>,
            id: &str,
        ) -> RollbackCodemodeOptions {
            RollbackCodemodeOptions {
                ctx: Arc::clone(host),
                connectors,
                name: None,
                execution_id: id.to_string(),
            }
        }

        #[tokio::test]
        async fn reverts_in_reverse_order_and_marks_each_reverted() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let id = applied_run(&rt, &[("a", "one"), ("a", "two"), ("a", "three")]).await;
            let ev = events();
            let connector = TestConnector::new("a", &ev)
                .reverting("one", Revert::Yes)
                .reverting("two", Revert::Yes)
                .reverting("three", Revert::Yes);
            rollback_codemode(options(&host, vec![connector.arc()], &id))
                .await
                .unwrap();
            assert_eq!(
                recorded(&ev),
                vec![
                    format!("revert a.three {id}"),
                    format!("revert a.two {id}"),
                    format!("revert a.one {id}"),
                    format!("dispose a {id} RolledBack"),
                ]
            );
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::RolledBack);
            for entry in state.log.iter().flatten() {
                assert_eq!(entry.state, ToolLogEntryState::Reverted);
            }
        }

        #[tokio::test]
        async fn skips_actions_whose_connector_is_not_configured() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let id = applied_run(&rt, &[("a", "one"), ("gone", "two")]).await;
            let ev = events();
            let connector = TestConnector::new("a", &ev).reverting("one", Revert::Yes);
            rollback_codemode(options(&host, vec![connector.arc()], &id))
                .await
                .unwrap();
            assert_eq!(
                recorded(&ev),
                vec![
                    format!("revert a.one {id}"),
                    format!("dispose a {id} RolledBack")
                ]
            );
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(
                state.log[1].as_ref().unwrap().state,
                ToolLogEntryState::Applied
            );
        }

        #[tokio::test]
        async fn does_not_count_a_false_revert_and_then_marks_and_disposes_nothing() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let id = applied_run(&rt, &[("a", "read")]).await;
            let ev = events();
            let connector = TestConnector::new("a", &ev).reverting("read", Revert::No);
            rollback_codemode(options(&host, vec![connector.arc()], &id))
                .await
                .unwrap();
            assert_eq!(recorded(&ev), vec![format!("revert a.read {id}")]);
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Completed);
            assert_eq!(
                state.log[0].as_ref().unwrap().state,
                ToolLogEntryState::Applied
            );
        }

        #[tokio::test]
        async fn collects_failures_and_still_reverts_the_rest() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let id = applied_run(
                &rt,
                &[("a", "one"), ("a", "bad1"), ("a", "two"), ("a", "bad2")],
            )
            .await;
            let ev = events();
            let connector = TestConnector::new("a", &ev)
                .reverting("one", Revert::Yes)
                .reverting("two", Revert::Yes)
                .reverting("bad1", Revert::Fail("boom one"))
                .reverting("bad2", Revert::Fail("boom two"));
            let result = rollback_codemode(options(&host, vec![connector.arc()], &id)).await;
            assert_eq!(
                result,
                Err(
                    "Rollback reverted 2 action(s) but 2 failed: a.bad2: boom two; \
                     a.bad1: boom one"
                        .to_string()
                )
            );
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::RolledBack);
            let states: Vec<_> = state.log.iter().flatten().map(|e| e.state).collect();
            assert_eq!(
                states,
                vec![
                    ToolLogEntryState::Reverted,
                    ToolLogEntryState::Applied,
                    ToolLogEntryState::Reverted,
                    ToolLogEntryState::Applied,
                ]
            );
            assert!(recorded(&ev).contains(&format!("dispose a {id} RolledBack")));
        }

        #[tokio::test]
        async fn all_failures_mark_and_dispose_nothing() {
            let host = Arc::new(FacetHost::in_memory());
            let rt = get_runtime(&host, None).unwrap();
            let id = applied_run(&rt, &[("a", "bad")]).await;
            let ev = events();
            let connector = TestConnector::new("a", &ev).reverting("bad", Revert::Fail("nope"));
            let result = rollback_codemode(options(&host, vec![connector.arc()], &id)).await;
            assert_eq!(
                result,
                Err("Rollback reverted 0 action(s) but 1 failed: a.bad: nope".to_string())
            );
            assert_eq!(recorded(&ev), vec![format!("revert a.bad {id}")]);
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Completed);
        }
    }

    mod proxy_tool_output {
        use super::*;

        fn entry() -> ToolLogEntry {
            ToolLogEntry {
                seq: 0,
                connector: "c".to_string(),
                method: "m".to_string(),
                args: None,
                result: Some(json!(1)),
                requires_approval: false,
                ephemeral: None,
                state: ToolLogEntryState::Applied,
            }
        }

        fn text(output: &ProxyToolOutput) -> String {
            serde_json::to_string(output).unwrap()
        }

        #[test]
        fn completed_has_status_first_and_leaves_absent_optionals_out() {
            let bare = ProxyToolOutput::Completed {
                execution_id: "e".to_string(),
                result: None,
                logs: None,
                calls: None,
            };
            assert_eq!(text(&bare), r#"{"status":"completed","executionId":"e"}"#);
            let full = ProxyToolOutput::Completed {
                execution_id: "e".to_string(),
                result: Some(json!(null)),
                logs: Some(vec!["l".to_string()]),
                calls: Some(vec![Some(entry())]),
            };
            assert_eq!(
                text(&full),
                r#"{"status":"completed","executionId":"e","result":null,"logs":["l"],"calls":[{"seq":0,"connector":"c","method":"m","result":1,"requiresApproval":false,"state":"applied"}]}"#
            );
        }

        #[test]
        fn paused_lists_the_pending_actions() {
            let pending = PendingAction {
                execution_id: "e".to_string(),
                seq: 1,
                connector: "c".to_string(),
                method: "m".to_string(),
                args: None,
            };
            let output = ProxyToolOutput::Paused {
                execution_id: "e".to_string(),
                pending: vec![pending],
                calls: Some(vec![]),
            };
            assert_eq!(
                text(&output),
                r#"{"status":"paused","executionId":"e","pending":[{"executionId":"e","seq":1,"connector":"c","method":"m"}],"calls":[]}"#
            );
        }

        #[test]
        fn error_carries_the_message() {
            let output = ProxyToolOutput::Error {
                execution_id: "".to_string(),
                error: "bad".to_string(),
                logs: None,
                calls: None,
            };
            assert_eq!(
                text(&output),
                r#"{"status":"error","executionId":"","error":"bad"}"#
            );
            let with_logs = ProxyToolOutput::Error {
                execution_id: "e".to_string(),
                error: "bad".to_string(),
                logs: Some(vec![]),
                calls: None,
            };
            assert_eq!(
                text(&with_logs),
                r#"{"status":"error","executionId":"e","error":"bad","logs":[]}"#
            );
        }
    }

    mod proxy_tool_input_schema {
        use super::*;

        const MESSAGE: &str = "Expected an object with a string code property";

        fn issues() -> Result<ProxyToolInput, Vec<StandardSchemaIssue>> {
            Err(vec![StandardSchemaIssue {
                message: MESSAGE.to_string(),
                path: None,
            }])
        }

        #[test]
        fn accepts_an_object_with_a_string_code() {
            assert_eq!(
                PROXY_SCHEMA.validate(&json!({"code": "x", "other": 1})),
                Ok(ProxyToolInput {
                    code: "x".to_string()
                })
            );
            assert_eq!(
                PROXY_SCHEMA.validate(&json!({"code": ""})),
                Ok(ProxyToolInput {
                    code: String::new()
                })
            );
        }

        #[test]
        fn rejects_a_non_string_code() {
            assert_eq!(PROXY_SCHEMA.validate(&json!({"code": 1})), issues());
            assert_eq!(PROXY_SCHEMA.validate(&json!({"code": null})), issues());
        }

        #[test]
        fn rejects_a_missing_code() {
            assert_eq!(PROXY_SCHEMA.validate(&json!({})), issues());
        }

        #[test]
        fn rejects_a_non_object() {
            for value in [json!(null), json!("code"), json!(["code"]), json!(3)] {
                assert_eq!(PROXY_SCHEMA.validate(&value), issues(), "{value}");
            }
        }

        #[test]
        fn json_schema_and_identity() {
            assert_eq!(
                ProxyToolInputSchema.json_schema(),
                json!({
                    "type": "object",
                    "properties": {"code": {"type": "string"}},
                    "required": ["code"],
                    "additionalProperties": false
                })
            );
            assert_eq!(ProxyToolInputSchema::VENDOR, "@cloudflare/codemode");
            assert_eq!(ProxyToolInputSchema::VERSION, 1);
        }
    }

    // ---------------------------------------------------------------------
    // Running code (22b)
    // ---------------------------------------------------------------------

    type Calls = Arc<Mutex<Vec<String>>>;

    /// A connector tool that records `<label> <args>` and returns `outcome`.
    fn recording_tool(
        label: &str,
        calls: &Calls,
        requires_approval: bool,
        replay: Option<Replay>,
        outcome: Result<Value, String>,
    ) -> ConnectorTool {
        let label = label.to_string();
        let calls = Arc::clone(calls);
        ConnectorTool {
            description: Some(format!("The {label} tool")),
            input_schema: None,
            output_schema: None,
            requires_approval,
            replay,
            execute: connector_execute(move |args, _ctx| {
                let label = label.clone();
                let calls = Arc::clone(&calls);
                let outcome = outcome.clone();
                async move {
                    let shown = args
                        .as_ref()
                        .map_or("undefined".to_string(), json_stringify);
                    calls.lock().unwrap().push(format!("{label} {shown}"));
                    outcome
                }
            }),
            revert: None,
        }
    }

    fn quickjs() -> Arc<dyn Executor> {
        Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default()))
    }

    /// A real executor and runtime, and one `items` connector.
    struct Harness {
        host: Arc<FacetHost>,
        executor: Arc<dyn Executor>,
        events: Arc<Mutex<Vec<String>>>,
        calls: Calls,
        connectors: Vec<Arc<dyn CodemodeConnector>>,
    }

    impl Harness {
        fn new() -> Self {
            let events = events();
            let calls: Calls = Arc::new(Mutex::new(Vec::new()));
            let items = TestConnector::new("items", &events)
                .with_tool(
                    "read",
                    recording_tool("read", &calls, false, None, Ok(json!({"v": 1}))),
                )
                .with_tool(
                    "write",
                    recording_tool("write", &calls, true, None, Ok(json!("written"))),
                )
                .with_tool(
                    "boom",
                    recording_tool("boom", &calls, false, None, Err("kaboom".to_string())),
                )
                .with_tool(
                    "peek",
                    recording_tool("peek", &calls, false, Some(Replay::Reexecute), Ok(json!(9))),
                );
            Harness {
                host: Arc::new(FacetHost::in_memory()),
                executor: quickjs(),
                events,
                calls,
                connectors: vec![items.arc()],
            }
        }

        fn options(&self, transform: Option<TransformResult>) -> CreateProxyToolOptions {
            CreateProxyToolOptions {
                ctx: Arc::clone(&self.host),
                connectors: self.connectors.clone(),
                executor: Arc::clone(&self.executor),
                name: None,
                description: None,
                connector_hints: None,
                max_executions: None,
                transform_result: transform,
            }
        }

        fn tool(&self) -> CodemodeTool {
            create_proxy_tool(self.options(None)).unwrap()
        }

        async fn run(&self, code: &str) -> ProxyToolOutput {
            self.tool()
                .execute(ProxyToolInput {
                    code: code.to_string(),
                })
                .await
                .unwrap()
        }

        async fn resume(
            &self,
            execution_id: &str,
            transform: Option<TransformResult>,
        ) -> ProxyToolOutput {
            resume_codemode(ResumeCodemodeOptions {
                ctx: Arc::clone(&self.host),
                connectors: self.connectors.clone(),
                executor: Arc::clone(&self.executor),
                name: None,
                execution_id: execution_id.to_string(),
                max_executions: None,
                transform_result: transform,
            })
            .await
            .unwrap()
        }

        fn runtime(&self) -> Arc<dyn RuntimeStub> {
            get_runtime(&self.host, None).unwrap()
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    fn execution_id(output: &ProxyToolOutput) -> String {
        match output {
            ProxyToolOutput::Completed { execution_id, .. }
            | ProxyToolOutput::Paused { execution_id, .. }
            | ProxyToolOutput::Error { execution_id, .. } => execution_id.clone(),
        }
    }

    fn error_text(output: &ProxyToolOutput) -> String {
        match output {
            ProxyToolOutput::Error { error, .. } => error.clone(),
            other => panic!("expected an error output, got {other:?}"),
        }
    }

    fn completed_result(output: &ProxyToolOutput) -> Option<Value> {
        match output {
            ProxyToolOutput::Completed { result, .. } => result.clone(),
            other => panic!("expected a completed output, got {other:?}"),
        }
    }

    /// A mock runtime: the real one, with chosen methods made to fail.
    struct FlakyStub {
        inner: CodemodeRuntime,
        fail_get_execution: bool,
        fail_mark_reverted: bool,
    }

    impl FlakyStub {
        fn new(fail_get_execution: bool, fail_mark_reverted: bool) -> Self {
            FlakyStub {
                inner: CodemodeRuntime::open_in_memory().unwrap(),
                fail_get_execution,
                fail_mark_reverted,
            }
        }
    }

    impl RuntimeStub for FlakyStub {
        fn begin<'a>(
            &'a self,
            code: &'a str,
            options: Option<BeginOptions>,
        ) -> BoxFuture<'a, Result<String, String>> {
            RuntimeStub::begin(&self.inner, code, options)
        }
        fn resume<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, Result<Option<ExecutionState>, String>> {
            RuntimeStub::resume(&self.inner, id)
        }
        fn decide<'a>(
            &'a self,
            execution_id: &'a str,
            seq: i64,
            connector: &'a str,
            method: &'a str,
            args: Option<&'a Value>,
            requires_approval: bool,
            ephemeral: bool,
        ) -> BoxFuture<'a, Result<ToolDecision, String>> {
            RuntimeStub::decide(
                &self.inner,
                execution_id,
                seq,
                connector,
                method,
                args,
                requires_approval,
                ephemeral,
            )
        }
        fn record_result<'a>(
            &'a self,
            execution_id: &'a str,
            seq: i64,
            result: Option<&'a Value>,
        ) -> BoxFuture<'a, Result<(), String>> {
            RuntimeStub::record_result(&self.inner, execution_id, seq, result)
        }
        fn complete<'a>(
            &'a self,
            execution_id: &'a str,
            result: Option<&'a Value>,
            logs: Option<&'a [String]>,
        ) -> BoxFuture<'a, Result<(), String>> {
            RuntimeStub::complete(&self.inner, execution_id, result, logs)
        }
        fn fail<'a>(
            &'a self,
            execution_id: &'a str,
            error: &'a str,
            logs: Option<&'a [String]>,
        ) -> BoxFuture<'a, Result<(), String>> {
            RuntimeStub::fail(&self.inner, execution_id, error, logs)
        }
        fn list_pending<'a>(
            &'a self,
            execution_id: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Vec<PendingAction>, String>> {
            RuntimeStub::list_pending(&self.inner, execution_id)
        }
        fn reject<'a>(
            &'a self,
            seq: i64,
            execution_id: &'a str,
        ) -> BoxFuture<'a, Result<bool, String>> {
            RuntimeStub::reject(&self.inner, seq, execution_id)
        }
        fn expire_paused(
            &self,
            max_age_ms: Option<i64>,
        ) -> BoxFuture<'_, Result<Vec<String>, String>> {
            RuntimeStub::expire_paused(&self.inner, max_age_ms)
        }
        fn actions_to_revert<'a>(
            &'a self,
            execution_id: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ToolLogEntry>, String>> {
            RuntimeStub::actions_to_revert(&self.inner, execution_id)
        }
        fn mark_reverted<'a>(
            &'a self,
            seq: i64,
            execution_id: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            if self.fail_mark_reverted {
                return Box::pin(async { Err("mark_reverted failed".to_string()) });
            }
            RuntimeStub::mark_reverted(&self.inner, seq, execution_id)
        }
        fn mark_rolled_back<'a>(
            &'a self,
            execution_id: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            RuntimeStub::mark_rolled_back(&self.inner, execution_id)
        }
        fn get_execution<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, Result<Option<ExecutionState>, String>> {
            if self.fail_get_execution {
                return Box::pin(async { Err("get_execution failed".to_string()) });
            }
            RuntimeStub::get_execution(&self.inner, id)
        }
        fn list_executions(
            &self,
            limit: Option<i64>,
        ) -> BoxFuture<'_, Result<Vec<ExecutionState>, String>> {
            RuntimeStub::list_executions(&self.inner, limit)
        }
        fn delete_execution<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
            RuntimeStub::delete_execution(&self.inner, id)
        }
        fn prune_executions(&self, keep: Option<i64>) -> BoxFuture<'_, Result<usize, String>> {
            RuntimeStub::prune_executions(&self.inner, keep)
        }
        fn save_snippet<'a>(
            &'a self,
            name: &'a str,
            options: SaveSnippetOptions,
        ) -> BoxFuture<'a, Result<Snippet, String>> {
            RuntimeStub::save_snippet(&self.inner, name, options)
        }
        fn get_snippet<'a>(
            &'a self,
            name: &'a str,
        ) -> BoxFuture<'a, Result<Option<Snippet>, String>> {
            RuntimeStub::get_snippet(&self.inner, name)
        }
        fn list_snippets(&self) -> BoxFuture<'_, Result<Vec<Snippet>, String>> {
            RuntimeStub::list_snippets(&self.inner)
        }
        fn delete_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<bool, String>> {
            RuntimeStub::delete_snippet(&self.inner, name)
        }
    }

    mod notify_pass_end {
        use super::*;

        #[tokio::test]
        async fn runs_every_hook() {
            let ev = events();
            let connectors = [
                TestConnector::new("a", &ev).arc(),
                TestConnector::new("b", &ev).arc(),
            ];
            notify_pass_end(&connectors, "e1", PassEndStatus::Paused).await;
            assert_eq!(
                sorted(recorded(&ev)),
                vec![
                    "pass_end a e1 Paused".to_string(),
                    "pass_end b e1 Paused".to_string(),
                ]
            );
        }
    }

    mod step_prelude {
        use super::*;

        #[test]
        fn is_the_typescript_text_with_the_sentinel() {
            let expected = "\n    codemode.step = async (name, fn) => {\n\
                \x20     const decision = await codemode.__stepDecide(name);\n\
                \x20     if (decision.kind === \"replay\") return decision.result;\n\
                \x20     // Anything other than \"execute\" (i.e. a pause from divergence) aborts\n\
                \x20     // the run; the reason is recorded on the execution.\n\
                \x20     if (decision.kind !== \"execute\") throw new Error(\"__CODEMODE_PAUSE__\");\n\
                \x20     const value = await fn();\n\
                \x20     await codemode.__stepRecord(decision.seq, value);\n\
                \x20     return value;\n\
                \x20   };";
            assert_eq!(step_prelude(), expected);
        }
    }

    mod number_to_seq {
        use super::*;

        #[test]
        fn accepts_whole_numbers_and_numeric_strings() {
            assert_eq!(number_to_seq(&json!(3)), Ok(3));
            assert_eq!(number_to_seq(&json!(3.0)), Ok(3));
            assert_eq!(number_to_seq(&json!(" 4 ")), Ok(4));
            assert_eq!(number_to_seq(&json!("")), Ok(0));
        }

        #[test]
        fn rejects_everything_else() {
            for value in [
                json!(1.5),
                json!("x"),
                json!(null),
                json!(true),
                json!([1]),
                json!("inf"),
            ] {
                let err = number_to_seq(&value).unwrap_err();
                assert!(
                    err.starts_with("codemode.__stepRecord: seq must be a whole number"),
                    "{value}: {err}"
                );
            }
        }
    }

    mod build_description {
        use super::*;

        fn two() -> Vec<Arc<dyn CodemodeConnector>> {
            let ev = events();
            vec![
                TestConnector::new("state", &ev).arc(),
                TestConnector::new("web", &ev).arc(),
            ]
        }

        #[test]
        fn the_default_text_for_two_connectors_with_one_hint() {
            let mut hints = IndexMap::new();
            hints.insert("state".to_string(), "the workspace filesystem".to_string());
            let text = build_description(&two(), None, Some(&hints));
            let expected = [
                "Execute JavaScript in a sandbox with access to connector SDKs.",
                "",
                "## Workflow",
                "",
                "1. `const matches = await codemode.search(\"short intent phrase\");`",
                "2. `const docs = await codemode.describe(matches.results[0].path);`",
                "3. Call the method: `await <connector>.<method>(args);`",
                "",
                "## Rules",
                "",
                "- The ONLY globals are `state`, `web` and `codemode` (plus standard JavaScript). There is no `host`, `fs`, `require`, `process`, or Node.js API — all I/O goes through the connectors below.",
                "- Never guess method names. If you have not used a connector in this conversation, run a discovery pass first: `codemode.search(query)` returns ranked matches across connector methods and saved snippets.",
                "- `codemode.describe(\"connector.method\")` returns TypeScript type declarations.",
                "- `codemode.step(name, fn)` wraps side-effectful or nondeterministic work (raw fetch, random, time) so it runs once and is replayed on resume. Use it for anything that isn't a connector call.",
                "- Some methods require approval. The run pauses until the user approves, then resumes automatically. Write code as if the call returns normally.",
                "- A result with `status: \"paused\"` means the run is awaiting human approval. Tell the user what is pending and wait — do NOT re-issue the code; the run resumes on its own once approved.",
                "- All code outside connector calls and `codemode.step` must be deterministic so resume can replay it.",
                "- Do not use `fetch` — use connector SDKs.",
                "",
                "## Snippets",
                "",
                "Snippets are saved scripts you can reuse.",
                "- `codemode.run(\"name\", input)` runs a saved snippet. Snippets appear in `codemode.search` results.",
                "- If a script may be saved as a snippet later, write it as `async (input) => { ... }` so it can take input.",
                "",
                "## Available connectors",
                "",
                "- `state` — the workspace filesystem",
                "- `web`",
            ]
            .join("\n");
            assert_eq!(text, expected);
        }

        #[test]
        fn a_custom_description_is_returned_unchanged() {
            assert_eq!(
                build_description(&two(), Some("my own"), None),
                "my own".to_string()
            );
        }

        #[test]
        fn an_empty_description_is_treated_as_absent() {
            let text = build_description(&two(), Some(""), None);
            assert!(text.starts_with("Execute JavaScript in a sandbox"));
        }

        #[test]
        fn an_empty_hint_is_treated_as_absent() {
            let mut hints = IndexMap::new();
            hints.insert("web".to_string(), String::new());
            let text = build_description(&two(), None, Some(&hints));
            assert!(text.ends_with("- `state`\n- `web`"));
        }
    }

    mod with_globals_hint {
        use super::*;

        fn setup() -> Setup {
            let ev = events();
            let connectors: IndexMap<String, Arc<dyn CodemodeConnector>> = ["a", "b"]
                .iter()
                .map(|n| (n.to_string(), TestConnector::new(n, &ev).arc()))
                .collect();
            Setup {
                connectors_by_name: connectors,
                descriptions: vec![],
                annotations: IndexMap::new(),
            }
        }

        const SUFFIX: &str = " (the only globals available in the sandbox are: a, b, codemode)";

        #[test]
        fn adds_the_globals_to_a_reference_error() {
            for message in ["foo is not defined", "x is not defined.", "is not defined"] {
                assert_eq!(
                    with_globals_hint(message, &setup()),
                    format!("{message}{SUFFIX}"),
                    "{message}"
                );
            }
        }

        #[test]
        fn leaves_other_messages_alone() {
            for message in [
                "this is not definedness",
                "isnot defined",
                "thisis not defined",
                "is not defined_",
                "nothing to see",
            ] {
                assert_eq!(with_globals_hint(message, &setup()), message, "{message}");
            }
        }

        #[test]
        fn a_second_occurrence_matches_after_a_first_that_does_not() {
            let message = "this is not definedness, then y is not defined";
            assert_eq!(
                with_globals_hint(message, &setup()),
                format!("{message}{SUFFIX}")
            );
        }
    }

    mod to_model_output {
        use super::*;
        use crate::codec::encode_bigint;

        #[test]
        fn drops_calls_and_keeps_the_key_order() {
            let output = json!({
                "status": "completed",
                "executionId": "e",
                "result": 1,
                "calls": [{"seq": 0}],
                "logs": ["a"]
            });
            let model = CodemodeTool::to_model_output(&output);
            assert_eq!(model.kind, "json");
            // Without the `preserve-order` feature the keys come out sorted.
            let expected = if cfg!(feature = "preserve-order") {
                r#"{"status":"completed","executionId":"e","result":1,"logs":["a"]}"#
            } else {
                r#"{"executionId":"e","logs":["a"],"result":1,"status":"completed"}"#
            };
            assert_eq!(json_stringify(&model.value), expected);
            assert_eq!(
                serde_json::to_string(&model).unwrap(),
                format!(r#"{{"type":"json","value":{expected}}}"#)
            );
        }

        #[test]
        fn truncates_long_logs() {
            let long = "x".repeat(300_000);
            let output = json!({"status": "completed", "executionId": "e", "logs": [long]});
            let model = CodemodeTool::to_model_output(&output);
            let logs = model.value.get("logs").unwrap();
            assert!(json_stringify(logs).len() < 300_000);
        }

        #[test]
        fn maps_a_bigint_envelope_to_its_digits() {
            let output = json!({"status": "completed", "result": {"n": encode_bigint("10")}});
            let model = CodemodeTool::to_model_output(&output);
            assert_eq!(model.value["result"], json!({"n": "10"}));
            assert_eq!(
                CodemodeTool::to_model_output(&encode_bigint("10")).value,
                json!("10")
            );
        }

        #[test]
        fn shows_binary_envelopes_as_json_stringify_shows_the_values() {
            use crate::codec::{BinaryKind, encode_codemode_value};
            let output = json!({"status": "completed", "result": {
                "bytes": encode_codemode_value(BinaryKind::Uint8Array, &[1, 2]),
                "buffer": encode_codemode_value(BinaryKind::ArrayBuffer, &[1, 2]),
                "big": [encode_bigint("7")],
            }});
            let model = CodemodeTool::to_model_output(&output);
            assert_eq!(
                model.value["result"],
                json!({"bytes": {"0": 1, "1": 2}, "buffer": {}, "big": ["7"]})
            );
        }

        #[test]
        fn leaves_non_objects_unchanged() {
            for value in [json!([1, 2]), json!("s"), json!(null), json!(3)] {
                assert_eq!(CodemodeTool::to_model_output(&value).value, value);
            }
        }
    }

    mod create_proxy_tool {
        use super::*;

        #[tokio::test]
        async fn a_read_completes() {
            let h = Harness::new();
            let out = h
                .run("async () => { return await items.read({id: 1}); }")
                .await;
            let ProxyToolOutput::Completed {
                result,
                logs,
                calls,
                ..
            } = &out
            else {
                panic!("{out:?}");
            };
            assert_eq!(result, &Some(json!({"v": 1})));
            assert_eq!(logs, &None);
            let calls = calls.as_ref().unwrap();
            assert_eq!(calls.len(), 1);
            let entry = calls[0].as_ref().unwrap();
            assert_eq!(entry.connector, "items");
            assert_eq!(entry.method, "read");
            assert_eq!(entry.state, ToolLogEntryState::Applied);
            assert_eq!(h.calls(), vec![r#"read {"id":1}"#.to_string()]);
            let id = execution_id(&out);
            assert_eq!(
                recorded(&h.events),
                vec![
                    format!("pass_end items {id} Completed"),
                    format!("dispose items {id} Completed"),
                ]
            );
        }

        #[tokio::test]
        async fn logs_come_back_with_the_result() {
            let h = Harness::new();
            let out = h
                .run("async () => { console.log('hi', 2); return 5; }")
                .await;
            let ProxyToolOutput::Completed { result, logs, .. } = out else {
                panic!();
            };
            assert_eq!(result, Some(json!(5)));
            assert_eq!(logs, Some(vec!["hi 2".to_string()]));
        }

        #[tokio::test]
        async fn an_approval_gated_call_pauses_and_resume_completes_it() {
            let h = Harness::new();
            let out = h
                .run("async () => { await items.write({x: 1}); return 'done'; }")
                .await;
            let id = execution_id(&out);
            let ProxyToolOutput::Paused { pending, calls, .. } = &out else {
                panic!("{out:?}");
            };
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].connector, "items");
            assert_eq!(pending[0].method, "write");
            assert_eq!(pending[0].args, Some(json!({"x": 1})));
            assert_eq!(calls.as_ref().unwrap().len(), 1);
            assert_eq!(h.calls(), Vec::<String>::new());
            // A pause fires `on_pass_end` only: the run may resume.
            assert_eq!(
                recorded(&h.events),
                vec![format!("pass_end items {id} Paused")]
            );

            let resumed = h.resume(&id, None).await;
            assert_eq!(completed_result(&resumed), Some(json!("done")));
            assert_eq!(h.calls(), vec![r#"write {"x":1}"#.to_string()]);
            assert_eq!(
                recorded(&h.events)[1..],
                [
                    format!("pass_end items {id} Completed"),
                    format!("dispose items {id} Completed"),
                ]
            );
        }

        #[tokio::test]
        async fn an_ephemeral_read_is_reexecuted_on_resume() {
            let h = Harness::new();
            let out = h
                .run("async () => { await items.peek({}); await items.write({}); return 1; }")
                .await;
            let id = execution_id(&out);
            h.resume(&id, None).await;
            // `peek` ran on both passes; `write` once.
            assert_eq!(
                h.calls(),
                vec![
                    "peek {}".to_string(),
                    "peek {}".to_string(),
                    "write {}".to_string()
                ]
            );
        }

        #[tokio::test]
        async fn oversized_code_gives_the_error_output_and_starts_nothing() {
            let h = Harness::new();
            let code = "x".repeat(MAX_DURABLE_VALUE_BYTES + 1);
            let out = h.run(&code).await;
            assert_eq!(
                out,
                ProxyToolOutput::Error {
                    execution_id: String::new(),
                    error: too_large_message("The execution code", MAX_DURABLE_VALUE_BYTES + 1),
                    logs: None,
                    calls: None,
                }
            );
            assert_eq!(h.runtime().list_executions(None).await, Ok(vec![]));
            assert_eq!(recorded(&h.events), Vec::<String>::new());
        }

        #[tokio::test]
        async fn a_sandbox_reference_error_gets_the_globals_hint() {
            let h = Harness::new();
            let out = h.run("async () => { return nope.x; }").await;
            let error = error_text(&out);
            assert!(error.contains("is not defined"), "{error}");
            assert!(
                error
                    .ends_with(" (the only globals available in the sandbox are: items, codemode)"),
                "{error}"
            );
            let state = h
                .runtime()
                .get_execution(&execution_id(&out))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.status, ExecutionStatus::Error);
            assert_eq!(state.error, Some(error));
        }

        #[tokio::test]
        async fn a_throwing_connector_tool_ends_the_run_as_an_error() {
            let h = Harness::new();
            let out = h
                .run("async () => { await items.boom({}); return 1; }")
                .await;
            let id = execution_id(&out);
            assert!(error_text(&out).contains("kaboom"), "{out:?}");
            let state = h.runtime().get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Error);
            assert_eq!(
                recorded(&h.events),
                vec![
                    format!("pass_end items {id} Error"),
                    format!("dispose items {id} Error"),
                ]
            );
        }

        #[tokio::test]
        async fn search_and_describe_work_in_the_sandbox() {
            let h = Harness::new();
            let out = h
                .run(
                    "async () => { const s = await codemode.search('read'); \
                     const d = await codemode.describe('items.read'); \
                     return { path: s.results[0].path, total: s.total, kind: d.kind }; }",
                )
                .await;
            let result = completed_result(&out).unwrap();
            assert_eq!(result["kind"], json!("method"));
            assert!(result["total"].as_i64().unwrap() >= 1);
            assert!(result["path"].as_str().unwrap().starts_with("items."));
        }

        #[test]
        fn rejects_reserved_and_duplicate_names_up_front() {
            let h = Harness::new();
            let ev = events();
            let mut options = h.options(None);
            options.connectors = vec![TestConnector::new("codemode", &ev).arc()];
            assert!(create_proxy_tool(options).is_err());
            let mut options = h.options(None);
            options.name = Some("bad name".to_string());
            assert!(create_proxy_tool(options).is_err());
        }

        #[test]
        fn the_description_and_schema_are_set() {
            let h = Harness::new();
            let mut options = h.options(None);
            options.connector_hints = Some(IndexMap::from([(
                "items".to_string(),
                "the items".to_string(),
            )]));
            let tool = create_proxy_tool(options).unwrap();
            assert!(tool.description.ends_with("- `items` — the items"));
            assert_eq!(tool.input_schema, PROXY_SCHEMA);
        }
    }

    mod codemode_step {
        use super::*;

        #[tokio::test]
        async fn a_steps_value_is_recorded_once_and_replayed_on_resume() {
            let h = Harness::new();
            // `Math.random()` differs on every run, so a step that re-ran on
            // resume would change `write`'s args and diverge.
            let out = h
                .run(
                    "async () => { \
                     const r = await codemode.step('r', async () => Math.random()); \
                     await items.write({r}); return r; }",
                )
                .await;
            let id = execution_id(&out);
            let ProxyToolOutput::Paused { pending, .. } = &out else {
                panic!("{out:?}");
            };
            let recorded_r = pending[0].args.as_ref().unwrap()["r"].clone();
            let resumed = h.resume(&id, None).await;
            assert_eq!(completed_result(&resumed), Some(recorded_r));
            assert_eq!(h.calls().len(), 1);
        }
    }

    mod ordering {
        use super::*;

        const CODE: &str = "async () => Promise.all([\
            items.read({i: 0}), codemode.step('s1', async () => 1), \
            items.read({i: 2}), codemode.step('s3', async () => 3), \
            items.read({i: 4}), codemode.step('s5', async () => 5), \
            items.read({i: 6}), codemode.step('s7', async () => 7), \
            items.read({i: 8}), codemode.step('s9', async () => 9)])";

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn parallel_calls_and_steps_are_numbered_in_call_order() {
            for round in 0..5 {
                let h = Harness::new();
                let out = h.run(CODE).await;
                let id = execution_id(&out);
                assert!(
                    matches!(out, ProxyToolOutput::Completed { .. }),
                    "round {round}: {out:?}"
                );
                let state = h.runtime().get_execution(&id).await.unwrap().unwrap();
                assert_eq!(state.log.len(), 10, "round {round}");
                for (seq, entry) in state.log.iter().enumerate() {
                    let entry = entry.as_ref().unwrap();
                    if seq % 2 == 0 {
                        assert_eq!(
                            (entry.connector.as_str(), entry.method.as_str()),
                            ("items", "read"),
                            "round {round} seq {seq}"
                        );
                        assert_eq!(
                            entry.args,
                            Some(json!({"i": seq})),
                            "round {round} seq {seq}"
                        );
                    } else {
                        assert_eq!(
                            (entry.connector.as_str(), entry.method.clone()),
                            (STEP_CONNECTOR, format!("s{seq}")),
                            "round {round} seq {seq}"
                        );
                    }
                }
            }
        }
    }

    mod codemode_run {
        use super::*;

        #[tokio::test]
        async fn a_saved_snippet_continues_the_same_cursor() {
            let h = Harness::new();
            let first = h
                .run("async (input) => await items.read({id: input?.id ?? 0})")
                .await;
            let source = execution_id(&first);
            h.runtime()
                .save_snippet(
                    "snip",
                    SaveSnippetOptions {
                        description: Some("reads".to_string()),
                        input_schema: None,
                        execution_id: source,
                    },
                )
                .await
                .unwrap();
            let out = h
                .run(
                    "async () => { const a = await items.read({a: 1}); \
                     const b = await codemode.run('snip', {id: 2}); return [a, b]; }",
                )
                .await;
            assert_eq!(completed_result(&out), Some(json!([{"v": 1}, {"v": 1}])));
            let state = h
                .runtime()
                .get_execution(&execution_id(&out))
                .await
                .unwrap()
                .unwrap();
            let args: Vec<_> = state
                .log
                .iter()
                .map(|e| e.as_ref().unwrap().args.clone())
                .collect();
            assert_eq!(args, vec![Some(json!({"a": 1})), Some(json!({"id": 2}))]);
        }

        #[tokio::test]
        async fn a_missing_snippet_gives_the_error_object() {
            let h = Harness::new();
            let out = h.run("async () => await codemode.run('nope')").await;
            assert_eq!(
                completed_result(&out),
                Some(json!({"error": "Snippet \"nope\" not found."}))
            );
        }

        #[tokio::test]
        async fn a_snippet_with_a_missing_connector_gives_the_error() {
            let h = Harness::new();
            let rt = h.runtime();
            let id = rt
                .begin(
                    "async () => 1",
                    Some(BeginOptions {
                        max_executions: None,
                        connectors: Some(vec!["items".to_string(), "gone".to_string()]),
                    }),
                )
                .await
                .unwrap();
            rt.save_snippet(
                "snip",
                SaveSnippetOptions {
                    description: None,
                    input_schema: None,
                    execution_id: id,
                },
            )
            .await
            .unwrap();
            let out = h.run("async () => await codemode.run('snip')").await;
            assert_eq!(
                completed_result(&out),
                Some(json!({
                    "error": "Snippet \"snip\" requires connector(s) \"gone\" that are not \
                              configured on this runtime."
                }))
            );
        }
    }

    mod divergence {
        use super::*;

        #[tokio::test]
        async fn changed_args_on_resume_give_the_divergence_error() {
            let h = Harness::new();
            // `Math.random()` outside `codemode.step` is not replayable.
            let out = h
                .run("async () => { await items.write({r: Math.random()}); return 1; }")
                .await;
            let id = execution_id(&out);
            assert!(matches!(out, ProxyToolOutput::Paused { .. }));
            let resumed = h.resume(&id, None).await;
            let error = error_text(&resumed);
            assert!(error.contains("replay divergence"), "{error}");
            assert_eq!(h.calls(), Vec::<String>::new());
            let state = h.runtime().get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Error);
        }
    }

    mod resume_codemode {
        use super::*;

        #[tokio::test]
        async fn on_a_completed_run_it_says_the_run_is_not_paused() {
            let h = Harness::new();
            let out = h.run("async () => 1").await;
            let id = execution_id(&out);
            let resumed = h.resume(&id, None).await;
            assert_eq!(
                resumed,
                ProxyToolOutput::Error {
                    execution_id: id.clone(),
                    error: format!(
                        "Execution \"{id}\" is not paused (status: completed); only a \
                         paused run can be approved."
                    ),
                    logs: None,
                    calls: None,
                }
            );
        }

        #[tokio::test]
        async fn on_a_rolled_back_run_the_status_is_snake_case() {
            assert_eq!(status_text(ExecutionStatus::RolledBack), "rolled_back");
        }

        #[tokio::test]
        async fn on_a_missing_id_it_says_there_is_nothing_to_resume() {
            let h = Harness::new();
            let resumed = h.resume("nope", None).await;
            assert_eq!(error_text(&resumed), "No execution \"nope\" to resume.");
            assert_eq!(execution_id(&resumed), "nope");
        }

        #[tokio::test]
        async fn with_a_recorded_connector_no_longer_configured_it_does_not_resume() {
            let h = Harness::new();
            let rt = h.runtime();
            let id = rt
                .begin(
                    "async () => 1",
                    Some(BeginOptions {
                        max_executions: None,
                        connectors: Some(vec!["items".to_string(), "gone".to_string()]),
                    }),
                )
                .await
                .unwrap();
            let decision = rt
                .decide(&id, 0, "gone", "m", None, true, false)
                .await
                .unwrap();
            assert_eq!(decision, ToolDecision::Pause { seq: 0 });
            let resumed = h.resume(&id, None).await;
            assert_eq!(
                error_text(&resumed),
                format!(
                    "Execution \"{id}\" requires connector(s) \"gone\" that are not \
                     configured on this runtime."
                )
            );
            // `resume` was not called: the run is still paused.
            let state = rt.get_execution(&id).await.unwrap().unwrap();
            assert_eq!(state.status, ExecutionStatus::Paused);
        }

        #[test]
        fn missing_connectors_lists_what_is_absent() {
            let available: HashSet<String> = ["a".to_string()].into();
            assert_eq!(
                missing_connectors(Some(&["a".to_string(), "b".to_string()]), &available),
                vec!["b".to_string()]
            );
            assert_eq!(missing_connectors(None, &available), Vec::<String>::new());
        }
    }

    mod run_pass {
        use super::*;

        #[tokio::test]
        async fn a_failing_runtime_still_ends_the_pass_once_with_error() {
            let ev = events();
            let stub = Arc::new(FlakyStub::new(true, false));
            let tool = create_proxy_tool(CreateProxyToolOptions {
                ctx: Arc::new(FacetHost::with_runtime(stub.clone())),
                connectors: vec![TestConnector::new("items", &ev).arc()],
                executor: quickjs(),
                name: None,
                description: None,
                connector_hints: None,
                max_executions: None,
                transform_result: None,
            })
            .unwrap();
            let result = tool
                .execute(ProxyToolInput {
                    code: "async () => 1".to_string(),
                })
                .await;
            assert_eq!(result, Err("get_execution failed".to_string()));
            let id = stub.inner.list_executions(None).await.unwrap()[0]
                .id
                .clone();
            assert_eq!(
                recorded(&ev),
                vec![
                    format!("pass_end items {id} Error"),
                    format!("dispose items {id} Error"),
                ]
            );
        }

        #[tokio::test]
        async fn a_failing_mark_reverted_is_collected_with_the_revert_errors() {
            let ev = events();
            let stub = Arc::new(FlakyStub::new(false, true));
            let host = Arc::new(FacetHost::with_runtime(stub.clone()));
            let id = stub.inner.begin("code", None).await.unwrap();
            stub.inner
                .decide(&id, 0, "a", "m", None, false, false)
                .await
                .unwrap();
            stub.inner
                .record_result(&id, 0, Some(&json!(1)))
                .await
                .unwrap();
            let connector = TestConnector::new("a", &ev).reverting("m", Revert::Yes);
            let result = rollback_codemode(RollbackCodemodeOptions {
                ctx: host,
                connectors: vec![connector.arc()],
                name: None,
                execution_id: id.clone(),
            })
            .await;
            assert_eq!(
                result,
                Err(
                    "Rollback reverted 0 action(s) but 1 failed: a.m: mark_reverted failed"
                        .to_string()
                )
            );
        }
    }

    mod apply_transform {
        use super::*;

        fn wrap() -> TransformResult {
            Arc::new(|result| Box::pin(async move { Ok(Some(json!({"t": result}))) }))
        }

        fn failing() -> TransformResult {
            Arc::new(|_| Box::pin(async { Err("bad transform".to_string()) }))
        }

        #[tokio::test]
        async fn is_applied_on_completion_and_on_resume() {
            let h = Harness::new();
            let tool = create_proxy_tool(h.options(Some(wrap()))).unwrap();
            let out = tool
                .execute(ProxyToolInput {
                    code: "async () => 7".to_string(),
                })
                .await
                .unwrap();
            assert_eq!(completed_result(&out), Some(json!({"t": 7})));
            // The raw result is what the audit trail keeps.
            let state = h
                .runtime()
                .get_execution(&execution_id(&out))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.result, Some(json!(7)));

            let tool = create_proxy_tool(h.options(Some(wrap()))).unwrap();
            let paused = tool
                .execute(ProxyToolInput {
                    code: "async () => { await items.write({}); return 'done'; }".to_string(),
                })
                .await
                .unwrap();
            // A pause is not transformed.
            assert!(matches!(paused, ProxyToolOutput::Paused { .. }));
            let resumed = h.resume(&execution_id(&paused), Some(wrap())).await;
            assert_eq!(completed_result(&resumed), Some(json!({"t": "done"})));
        }

        #[tokio::test]
        async fn a_failing_transform_returns_the_raw_result() {
            let h = Harness::new();
            let tool = create_proxy_tool(h.options(Some(failing()))).unwrap();
            let out = tool
                .execute(ProxyToolInput {
                    code: "async () => 7".to_string(),
                })
                .await
                .unwrap();
            assert_eq!(completed_result(&out), Some(json!(7)));
        }
    }
}
