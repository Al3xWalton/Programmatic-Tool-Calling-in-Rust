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
//! Rust port: this first part of the file has the runtime stub, the public
//! types, the facet handle, reject, pending, expire and rollback, and the
//! connector lifecycle helpers. Running code (the connector bindings, the
//! platform provider, `runPass`, `createProxyTool` and `resumeCodemode`) is
//! ported next.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::connectors::{
    CodemodeConnector, ExecutionEndStatus, ToolAnnotations, ToolExecuteContext,
};
use crate::executor_types::{BoxFuture, Executor};
use crate::runtime::{
    BeginOptions, CodemodeRuntime, ExecutionState, PendingAction, ToolDecision, ToolLogEntry,
};
use crate::snippet::{SaveSnippetOptions, Snippet};

// Connector annotations, flattened to "connector.method" → annotation.
// Rust port: a `Record` keeps insertion order, as an `IndexMap` does.
pub type AnnotationMap = IndexMap<String, ToolAnnotations>;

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
pub const PROXY_SCHEMA: ProxyToolInputSchema = ProxyToolInputSchema;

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
// Shared facet handle
// ---------------------------------------------------------------------------

/// Default runtime name when none is given.
pub const DEFAULT_RUNTIME_NAME: &str = "default";

/// The facet is keyed by an explicit runtime *name* (default `"default"`), not
/// by the connector set: a runtime keeps its executions and snippets when
/// connectors are added or removed. Staleness is handled as data instead —
/// every execution and snippet records the connector names it needs, and
/// resume/snippet-run verifies they are present, failing with a clear error
/// when one is missing.
// Rust port: `/^[a-zA-Z0-9_.-]+$/` is written by hand: one or more ASCII
// letters, digits, `_`, `.` or `-`. (`$` without the `m` flag matches only at
// the very end, so a trailing newline fails, as it does here.)
pub fn runtime_facet_name(name: Option<&str>) -> Result<String, String> {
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

pub fn get_runtime(ctx: &FacetHost, name: Option<&str>) -> Result<Arc<dyn RuntimeStub>, String> {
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

// Rust port: only the options type is here; `resumeCodemode` is ported next.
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
    use crate::connectors::ConnectorTools;
    use crate::connectors::base::ConnectorState;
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
    }

    impl TestConnector {
        fn new(name: &str, events: &Arc<Mutex<Vec<String>>>) -> Self {
            TestConnector {
                name: name.to_string(),
                state: ConnectorState::default(),
                events: Arc::clone(events),
                panic_in_dispose: false,
                reverts: HashMap::new(),
            }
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
            Box::pin(async { Ok(ConnectorTools::new()) })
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
}
