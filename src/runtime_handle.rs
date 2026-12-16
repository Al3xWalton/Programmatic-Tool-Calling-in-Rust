//! Port of packages/codemode/src/runtime-handle.ts (codemode 0.5.9, 4d40001).
//!
//! `createCodemodeRuntime`: the developer-facing handle on a durable Code Mode
//! runtime. It creates the model-facing tool, runs code directly, searches and
//! describes connectors, approves and rejects pending actions, and exposes the
//! audit trail and snippet curation.

use std::sync::Arc;

use indexmap::IndexMap;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;

use crate::connectors::{
    CodemodeConnector, ConnectorDescription, DescribeOutput, ExecutionEndStatus, SearchOutput,
    describe_target, search_connectors,
};
use crate::executor_types::{BoxFuture, Executor};
use crate::proxy_tool::{
    CodemodeTool, CreateProxyToolOptions, ExpireCodemodeOptions, FacetHost, PendingCodemodeOptions,
    ProxyToolInput, ProxyToolOutput, RejectCodemodeOptions, ResumeCodemodeOptions,
    RollbackCodemodeOptions, TransformResult, create_proxy_tool, dispose_connectors,
    expire_codemode, get_codemode_runtime, pending_codemode, reject_codemode, resume_codemode,
    rollback_codemode, validate_connector_names,
};
use crate::runtime::{ExecutionState, ExecutionStatus, PendingAction};
use crate::snippet::{SaveSnippetOptions, Snippet};

// Rust port: `ctx` is an `Arc<FacetHost>` (see `FacetHost`), and the connectors
// and executor are shared trait objects, as in `CreateProxyToolOptions`.
pub struct CreateCodemodeRuntimeOptions {
    pub ctx: Arc<FacetHost>,
    pub connectors: Vec<Arc<dyn CodemodeConnector>>,
    pub executor: Arc<dyn Executor>,
    /// Runtime name — the durable identity of this runtime's facet (its
    /// executions and snippets). Defaults to `"default"`. Use distinct names for
    /// runtimes that should keep separate histories. Adding or removing
    /// connectors does NOT change the identity: each execution/snippet records
    /// the connector names it needs, and resuming/re-running verifies they are
    /// still configured.
    pub name: Option<String>,
    /// How many terminal (completed/error) executions to retain per runtime.
    /// Older ones are pruned automatically when a new run begins. Running and
    /// paused executions are never pruned (see `expirePaused`). Defaults to 50.
    pub max_executions: Option<i64>,
    /// Optionally reshape the model-facing result of a completed run before it is
    /// returned — e.g. `(r) => truncateResult(r)` to cap response size. The raw
    /// result is still recorded on the execution, so the audit trail is intact.
    /// Applies to both the initial run and a resume after approval.
    pub transform_result: Option<TransformResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodemodeRuntimeToolOptions {
    pub description: Option<String>,
    /// One-line hints rendered next to each connector in the default tool
    /// description (keyed by connector name). Ignored when a custom
    /// `description` is given.
    // Rust port: a `Record` is an `IndexMap`, keeping insertion order.
    pub connector_hints: Option<IndexMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodemodeApproveOptions {
    /// Execution to approve and resume. Get it from `pending()` or the tool output.
    pub execution_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodemodeRejectOptions {
    pub seq: i64,
    /// Execution to reject within. Get it from `pending()`.
    pub execution_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodemodeRollbackOptions {
    /// Execution to roll back. Get it from `executions()` or the tool output.
    pub execution_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodemodeExpireOptions {
    /// Expire non-terminal runs whose last state change is older than this.
    /// Defaults to 24 hours.
    pub max_age_ms: Option<i64>,
}

// Rust port: the TypeScript interface is a trait. Each async method returns a
// `BoxFuture` so the trait is usable as `dyn CodemodeRuntimeHandle`, and
// `Err(String)` stands for a thrown `Error`'s message (`tool` can fail
// synchronously, so it returns a `Result` itself). An optional argument is an
// `Option`, with `None` for `undefined`.
pub trait CodemodeRuntimeHandle: Send + Sync {
    /// Create the AI SDK-compatible model-facing Code Mode tool.
    fn tool(&self, options: Option<CodemodeRuntimeToolOptions>) -> Result<CodemodeTool, String>;
    /// Execute code directly, without adapting the runtime to an AI SDK tool.
    fn execute(&self, input: ProxyToolInput) -> BoxFuture<'_, Result<ProxyToolOutput, String>>;
    /// Search connector methods and saved snippets.
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<SearchOutput, String>>;
    /// Get on-demand TypeScript documentation for a connector method or snippet.
    fn describe<'a>(&'a self, target: &'a str) -> BoxFuture<'a, Result<DescribeOutput, String>>;
    fn approve(
        &self,
        options: CodemodeApproveOptions,
    ) -> BoxFuture<'_, Result<ProxyToolOutput, String>>;
    /// Reject a pending action, ending the run. Returns whether the reject
    /// actually terminated it — `false` when the action was no longer pending
    /// (approved or rejected from elsewhere, or expired), in which case the run
    /// was NOT rejected and the action may have executed.
    fn reject(&self, options: CodemodeRejectOptions) -> BoxFuture<'_, Result<bool, String>>;
    fn rollback(&self, options: CodemodeRollbackOptions) -> BoxFuture<'_, Result<(), String>>;
    fn pending<'a>(
        &'a self,
        execution_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<PendingAction>, String>>;
    /// Expire stale non-terminal runs (neither is ever auto-pruned), disposing
    /// per-execution connector resources: paused runs nobody approved are marked
    /// rejected; running runs whose host died mid-pass are marked error. Call
    /// from a recurring alarm/scheduled task. Returns the expired ids.
    fn expire_paused(
        &self,
        options: Option<CodemodeExpireOptions>,
    ) -> BoxFuture<'_, Result<Vec<String>, String>>;
    /// All executions, newest first — the audit trail. Optionally capped.
    fn executions(&self, limit: Option<i64>) -> BoxFuture<'_, Result<Vec<ExecutionState>, String>>;
    /// Delete a single execution from the audit trail. Deleting a non-terminal
    /// execution also disposes its per-execution connector resources.
    fn delete_execution<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>>;
    /// Prune terminal executions, keeping the newest `keep`.
    fn prune_executions(&self, keep: Option<i64>) -> BoxFuture<'_, Result<usize, String>>;
    /// Promote an execution's script to a named, reusable snippet.
    fn save_snippet<'a>(
        &'a self,
        name: &'a str,
        options: SaveSnippetOptions,
    ) -> BoxFuture<'a, Result<Snippet, String>>;
    fn snippets(&self) -> BoxFuture<'_, Result<Vec<Snippet>, String>>;
    fn delete_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<bool, String>>;
}

// Rust port: the constructor throws for an invalid connector set, so this
// returns `Err` with the message.
pub fn create_codemode_runtime(
    options: CreateCodemodeRuntimeOptions,
) -> Result<Arc<dyn CodemodeRuntimeHandle>, String> {
    Ok(Arc::new(DefaultCodemodeRuntimeHandle::new(options)?))
}

struct DefaultCodemodeRuntimeHandle {
    options: CreateCodemodeRuntimeOptions,
    // Rust port: `#executionTool ??= this.tool()` is a `OnceCell` filled by
    // `get_or_try_init`. A `tool()` error is not cached: the throw happens
    // before the assignment, so `??=` assigns only on success, and so does this.
    execution_tool: OnceCell<CodemodeTool>,
    // Rust port: `#descriptionsPromise ??= Promise.all(...)` caches the promise,
    // a rejection included, so the cell holds the `Result` itself.
    descriptions: OnceCell<Result<Vec<ConnectorDescription>, String>>,
}

impl DefaultCodemodeRuntimeHandle {
    fn new(options: CreateCodemodeRuntimeOptions) -> Result<Self, String> {
        validate_connector_names(&options.connectors)?;
        Ok(DefaultCodemodeRuntimeHandle {
            options,
            execution_tool: OnceCell::new(),
            descriptions: OnceCell::new(),
        })
    }

    // Rust port: `Promise.all` over every `describe()`, keeping connector
    // order, is a `JoinSet` of tasks that each own their `Arc` connector; the
    // results are put back in order, and the first error to arrive is the
    // error (as `Promise.all` rejects with the first rejection). A panic in a
    // `describe` is reported as an error.
    async fn descriptions(&self) -> Result<Vec<ConnectorDescription>, String> {
        self.descriptions
            .get_or_init(|| async {
                let mut pending = JoinSet::new();
                for (index, connector) in self.options.connectors.iter().enumerate() {
                    let connector = Arc::clone(connector);
                    pending.spawn(async move { (index, connector.describe().await) });
                }
                let mut described: Vec<Option<ConnectorDescription>> =
                    vec![None; self.options.connectors.len()];
                while let Some(joined) = pending.join_next().await {
                    let (index, description) = joined.map_err(|err| err.to_string())?;
                    described[index] = Some(description?);
                }
                Ok(described.into_iter().flatten().collect())
            })
            .await
            .clone()
    }

    fn runtime(&self) -> Result<Arc<dyn crate::proxy_tool::RuntimeStub>, String> {
        get_codemode_runtime(&self.options.ctx, self.options.name.as_deref())
    }
}

impl CodemodeRuntimeHandle for DefaultCodemodeRuntimeHandle {
    fn tool(&self, options: Option<CodemodeRuntimeToolOptions>) -> Result<CodemodeTool, String> {
        let (description, connector_hints) = match options {
            Some(options) => (options.description, options.connector_hints),
            None => (None, None),
        };
        create_proxy_tool(CreateProxyToolOptions {
            ctx: Arc::clone(&self.options.ctx),
            executor: Arc::clone(&self.options.executor),
            connectors: self.options.connectors.clone(),
            name: self.options.name.clone(),
            description,
            connector_hints,
            max_executions: self.options.max_executions,
            transform_result: self.options.transform_result.clone(),
        })
    }

    fn execute(&self, input: ProxyToolInput) -> BoxFuture<'_, Result<ProxyToolOutput, String>> {
        Box::pin(async move {
            let tool = self
                .execution_tool
                .get_or_try_init(|| async { self.tool(None) })
                .await?;
            tool.execute(input).await
        })
    }

    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<SearchOutput, String>> {
        Box::pin(async move {
            let (descriptions, snippets) = tokio::join!(self.descriptions(), self.snippets());
            Ok(search_connectors(
                query,
                &descriptions?,
                Some(snippets?.as_slice()),
            ))
        })
    }

    fn describe<'a>(&'a self, target: &'a str) -> BoxFuture<'a, Result<DescribeOutput, String>> {
        Box::pin(async move {
            let (descriptions, snippets) = tokio::join!(self.descriptions(), self.snippets());
            Ok(describe_target(
                target,
                &descriptions?,
                Some(snippets?.as_slice()),
            ))
        })
    }

    fn approve(
        &self,
        options: CodemodeApproveOptions,
    ) -> BoxFuture<'_, Result<ProxyToolOutput, String>> {
        Box::pin(resume_codemode(ResumeCodemodeOptions {
            ctx: Arc::clone(&self.options.ctx),
            executor: Arc::clone(&self.options.executor),
            connectors: self.options.connectors.clone(),
            name: self.options.name.clone(),
            execution_id: options.execution_id,
            max_executions: self.options.max_executions,
            transform_result: self.options.transform_result.clone(),
        }))
    }

    fn reject(&self, options: CodemodeRejectOptions) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(reject_codemode(RejectCodemodeOptions {
            ctx: Arc::clone(&self.options.ctx),
            connectors: self.options.connectors.clone(),
            name: self.options.name.clone(),
            seq: options.seq,
            execution_id: options.execution_id,
        }))
    }

    fn rollback(&self, options: CodemodeRollbackOptions) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(rollback_codemode(RollbackCodemodeOptions {
            ctx: Arc::clone(&self.options.ctx),
            connectors: self.options.connectors.clone(),
            name: self.options.name.clone(),
            execution_id: options.execution_id,
        }))
    }

    fn pending<'a>(
        &'a self,
        execution_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<PendingAction>, String>> {
        Box::pin(pending_codemode(PendingCodemodeOptions {
            ctx: Arc::clone(&self.options.ctx),
            name: self.options.name.clone(),
            execution_id: execution_id.map(str::to_string),
        }))
    }

    fn expire_paused(
        &self,
        options: Option<CodemodeExpireOptions>,
    ) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(expire_codemode(ExpireCodemodeOptions {
            ctx: Arc::clone(&self.options.ctx),
            connectors: self.options.connectors.clone(),
            name: self.options.name.clone(),
            max_age_ms: options.and_then(|options| options.max_age_ms),
        }))
    }

    fn executions(&self, limit: Option<i64>) -> BoxFuture<'_, Result<Vec<ExecutionState>, String>> {
        Box::pin(async move { self.runtime()?.list_executions(limit).await })
    }

    fn delete_execution<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let runtime = self.runtime()?;
            // A non-terminal execution still owns per-execution connector resources
            // (e.g. a browser session) that `disposeExecution` would normally release
            // on its terminal transition — deleting the record must not leak them.
            let state = runtime.get_execution(id).await?;
            let deleted = runtime.delete_execution(id).await?;
            if deleted
                && matches!(
                    state.map(|state| state.status),
                    Some(ExecutionStatus::Paused | ExecutionStatus::Running)
                )
            {
                dispose_connectors(&self.options.connectors, id, ExecutionEndStatus::Rejected)
                    .await;
            }
            Ok(deleted)
        })
    }

    fn prune_executions(&self, keep: Option<i64>) -> BoxFuture<'_, Result<usize, String>> {
        Box::pin(async move { self.runtime()?.prune_executions(keep).await })
    }

    fn save_snippet<'a>(
        &'a self,
        name: &'a str,
        options: SaveSnippetOptions,
    ) -> BoxFuture<'a, Result<Snippet, String>> {
        Box::pin(async move { self.runtime()?.save_snippet(name, options).await })
    }

    fn snippets(&self) -> BoxFuture<'_, Result<Vec<Snippet>, String>> {
        Box::pin(async move { self.runtime()?.list_snippets().await })
    }

    fn delete_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move { self.runtime()?.delete_snippet(name).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{Value, json};

    use crate::codec::encode_bigint;
    use crate::connectors::SearchKind;
    use crate::connectors::base::{ConnectorState, ConnectorTools};
    use crate::connectors::types::{DescribeKind, ToolAnnotations};
    use crate::executor_types::{ExecuteOptions, ExecuteResult, ResolvedProvider};
    use crate::js::{json_stringify, utf16_len};
    use crate::json_schema_types::{JsonSchemaToolDescriptor, JsonSchemaToolDescriptors};
    use crate::proxy_tool::{ModelOutput, RuntimeStub};
    use crate::runtime::{BeginOptions, ToolDecision, ToolLogEntry};

    // Rust port: `createMockCtx(runtimeStub)` is `FacetHost::with_runtime`, and
    // `vi.fn` mock methods are a `MockRuntime`: each method records its call
    // (name and arguments as JSON) and returns the value the test configured.
    // A method the test doesn't configure returns `Err("not mocked: <method>")`,
    // standing in for the method a plain `{}` stub doesn't have.
    #[derive(Default)]
    struct MockRuntime {
        calls: Mutex<Vec<(String, Value)>>,
        begin: Option<String>,
        resume: Option<Option<ExecutionState>>,
        get_execution: Option<Option<ExecutionState>>,
        complete: Option<()>,
        list_pending: Option<Vec<PendingAction>>,
        list_executions: Option<Vec<ExecutionState>>,
        delete_execution: Option<bool>,
        save_snippet: Option<Snippet>,
        list_snippets: Option<Vec<Snippet>>,
        delete_snippet: Option<bool>,
    }

    impl MockRuntime {
        fn reply<T: Clone + Send + 'static>(
            &self,
            method: &str,
            args: Value,
            configured: &Option<T>,
        ) -> BoxFuture<'static, Result<T, String>> {
            self.calls.lock().unwrap().push((method.to_string(), args));
            let reply = configured
                .clone()
                .ok_or_else(|| format!("not mocked: {method}"));
            Box::pin(async move { reply })
        }

        fn calls_of(&self, method: &str) -> Vec<Value> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == method)
                .map(|(_, args)| args.clone())
                .collect()
        }
    }

    impl RuntimeStub for MockRuntime {
        fn begin<'a>(
            &'a self,
            code: &'a str,
            _options: Option<BeginOptions>,
        ) -> BoxFuture<'a, Result<String, String>> {
            self.reply("begin", json!([code]), &self.begin)
        }
        fn resume<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, Result<Option<ExecutionState>, String>> {
            self.reply("resume", json!([id]), &self.resume)
        }
        fn decide<'a>(
            &'a self,
            _execution_id: &'a str,
            _seq: i64,
            _connector: &'a str,
            _method: &'a str,
            _args: Option<&'a Value>,
            _requires_approval: bool,
            _ephemeral: bool,
        ) -> BoxFuture<'a, Result<ToolDecision, String>> {
            self.reply("decide", json!([]), &None)
        }
        fn record_result<'a>(
            &'a self,
            _execution_id: &'a str,
            _seq: i64,
            _result: Option<&'a Value>,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.reply("record_result", json!([]), &None)
        }
        fn complete<'a>(
            &'a self,
            execution_id: &'a str,
            result: Option<&'a Value>,
            logs: Option<&'a [String]>,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.reply(
                "complete",
                json!([execution_id, result, logs]),
                &self.complete,
            )
        }
        fn fail<'a>(
            &'a self,
            _execution_id: &'a str,
            _error: &'a str,
            _logs: Option<&'a [String]>,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.reply("fail", json!([]), &None)
        }
        fn list_pending<'a>(
            &'a self,
            execution_id: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Vec<PendingAction>, String>> {
            self.reply("list_pending", json!([execution_id]), &self.list_pending)
        }
        fn reject<'a>(
            &'a self,
            _seq: i64,
            _execution_id: &'a str,
        ) -> BoxFuture<'a, Result<bool, String>> {
            self.reply("reject", json!([]), &None)
        }
        fn expire_paused(
            &self,
            _max_age_ms: Option<i64>,
        ) -> BoxFuture<'_, Result<Vec<String>, String>> {
            self.reply("expire_paused", json!([]), &None)
        }
        fn actions_to_revert<'a>(
            &'a self,
            _execution_id: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ToolLogEntry>, String>> {
            self.reply("actions_to_revert", json!([]), &None)
        }
        fn mark_reverted<'a>(
            &'a self,
            _seq: i64,
            _execution_id: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.reply("mark_reverted", json!([]), &None)
        }
        fn mark_rolled_back<'a>(
            &'a self,
            _execution_id: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.reply("mark_rolled_back", json!([]), &None)
        }
        fn get_execution<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, Result<Option<ExecutionState>, String>> {
            self.reply("get_execution", json!([id]), &self.get_execution)
        }
        fn list_executions(
            &self,
            limit: Option<i64>,
        ) -> BoxFuture<'_, Result<Vec<ExecutionState>, String>> {
            self.reply("list_executions", json!([limit]), &self.list_executions)
        }
        fn delete_execution<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
            self.reply("delete_execution", json!([id]), &self.delete_execution)
        }
        fn prune_executions(&self, _keep: Option<i64>) -> BoxFuture<'_, Result<usize, String>> {
            self.reply("prune_executions", json!([]), &None)
        }
        fn save_snippet<'a>(
            &'a self,
            name: &'a str,
            options: SaveSnippetOptions,
        ) -> BoxFuture<'a, Result<Snippet, String>> {
            self.reply(
                "save_snippet",
                json!([name, serde_json::to_value(&options).unwrap()]),
                &self.save_snippet,
            )
        }
        fn get_snippet<'a>(
            &'a self,
            _name: &'a str,
        ) -> BoxFuture<'a, Result<Option<Snippet>, String>> {
            self.reply("get_snippet", json!([]), &None)
        }
        fn list_snippets(&self) -> BoxFuture<'_, Result<Vec<Snippet>, String>> {
            self.reply("list_snippets", json!([]), &self.list_snippets)
        }
        fn delete_snippet<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<bool, String>> {
            self.reply("delete_snippet", json!([name]), &self.delete_snippet)
        }
    }

    fn mock_ctx(runtime: &Arc<MockRuntime>) -> Arc<FacetHost> {
        Arc::new(FacetHost::with_runtime(
            Arc::clone(runtime) as Arc<dyn RuntimeStub>
        ))
    }

    // `createMockExecutor(result)`: records its calls, returns `{ result }`.
    struct MockExecutor {
        result: Value,
        calls: AtomicUsize,
    }

    impl MockExecutor {
        fn new(result: Value) -> Arc<Self> {
            Arc::new(MockExecutor {
                result,
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl Executor for MockExecutor {
        fn execute<'a>(
            &'a self,
            _code: &'a str,
            _providers: Vec<ResolvedProvider>,
            _options: Option<ExecuteOptions>,
        ) -> BoxFuture<'a, ExecuteResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let result = self.result.clone();
            Box::pin(async move {
                ExecuteResult {
                    result: Some(result),
                    error: None,
                    logs: None,
                }
            })
        }
    }

    // A connector with a name, a configured `describe` (counted), and a record
    // of the `dispose_execution` hooks it receives.
    struct TestConnector {
        name: String,
        state: ConnectorState,
        description: Option<ConnectorDescription>,
        describes: AtomicUsize,
        events: Mutex<Vec<String>>,
    }

    impl TestConnector {
        fn named(name: &str) -> Arc<Self> {
            Self::with_description(name, None)
        }

        fn with_description(name: &str, description: Option<ConnectorDescription>) -> Arc<Self> {
            Arc::new(TestConnector {
                name: name.to_string(),
                state: ConnectorState::default(),
                description,
                describes: AtomicUsize::new(0),
                events: Mutex::new(Vec::new()),
            })
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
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
        fn describe(&self) -> BoxFuture<'_, Result<ConnectorDescription, String>> {
            self.describes.fetch_add(1, Ordering::SeqCst);
            let description = self
                .description
                .clone()
                .unwrap_or_else(|| ConnectorDescription {
                    name: self.name.clone(),
                    instructions: None,
                    descriptors: JsonSchemaToolDescriptors::new(),
                    annotations: None,
                });
            Box::pin(async move { Ok(description) })
        }
        fn dispose_execution(
            &self,
            execution_id: &str,
            status: ExecutionEndStatus,
        ) -> BoxFuture<'_, ()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("dispose {} {execution_id} {status:?}", self.name));
            Box::pin(async {})
        }
    }

    fn connectors(list: &[&Arc<TestConnector>]) -> Vec<Arc<dyn CodemodeConnector>> {
        list.iter()
            .map(|c| Arc::clone(*c) as Arc<dyn CodemodeConnector>)
            .collect()
    }

    fn options(
        ctx: Arc<FacetHost>,
        executor: Arc<MockExecutor>,
        connectors: Vec<Arc<dyn CodemodeConnector>>,
    ) -> CreateCodemodeRuntimeOptions {
        CreateCodemodeRuntimeOptions {
            ctx,
            connectors,
            executor,
            name: None,
            max_executions: None,
            transform_result: None,
        }
    }

    fn snippet(name: &str, description: &str, code: &str) -> Snippet {
        Snippet {
            name: name.to_string(),
            description: description.to_string(),
            code: code.to_string(),
            saved_at: 1,
            input_schema: None,
            connectors: None,
        }
    }

    fn execution(id: &str, code: &str, status: ExecutionStatus) -> ExecutionState {
        ExecutionState {
            id: id.to_string(),
            code: code.to_string(),
            status,
            log: Vec::new(),
            result: None,
            error: None,
            logs: None,
            connectors: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    mod create_codemode_runtime {
        use super::*;

        #[test]
        fn rejects_duplicate_and_reserved_connector_names_up_front() {
            let ctx = mock_ctx(&Arc::new(MockRuntime::default()));
            let named = |name: &str| TestConnector::named(name);
            let (state_a, state_b) = (named("state"), named("state"));
            let reserved = named("codemode");
            let (state, cdp) = (named("state"), named("cdp"));

            let duplicate = create_codemode_runtime(options(
                Arc::clone(&ctx),
                MockExecutor::new(json!("ok")),
                connectors(&[&state_a, &state_b]),
            ));
            assert!(
                duplicate
                    .err()
                    .unwrap()
                    .contains("Duplicate connector name \"state\"")
            );

            let reserved = create_codemode_runtime(options(
                Arc::clone(&ctx),
                MockExecutor::new(json!("ok")),
                connectors(&[&reserved]),
            ));
            assert!(reserved.err().unwrap().contains("reserved"));

            assert!(
                create_codemode_runtime(options(
                    ctx,
                    MockExecutor::new(json!("ok")),
                    connectors(&[&state, &cdp]),
                ))
                .is_ok()
            );
        }

        // Rust port: not ported: "throws a clear error when CodemodeRuntime is
        // not exported": it checks a Workers `ctx.exports` entry; `FacetHost`
        // always knows how to make the runtime (see `FacetHost`).

        #[tokio::test]
        async fn exposes_the_model_facing_tool_from_the_runtime_handle() {
            let runtime = create_codemode_runtime(options(
                mock_ctx(&Arc::new(MockRuntime::default())),
                MockExecutor::new(json!("ok")),
                Vec::new(),
            ))
            .unwrap();

            let codemode = runtime.tool(None).unwrap();

            // Rust port: `codemode.execute` is a method, so it is always defined.
            assert!(!codemode.description.is_empty());

            // Rust port: `asSchema(inputSchema)` is `ProxyToolInputSchema`.
            let input_schema = codemode.input_schema;
            assert_eq!(
                input_schema.json_schema(),
                json!({
                    "type": "object",
                    "properties": { "code": { "type": "string" } },
                    "required": ["code"],
                    "additionalProperties": false
                })
            );
            assert_eq!(
                input_schema.validate(&json!({ "code": "return 1" })),
                Ok(ProxyToolInput {
                    code: "return 1".to_string()
                })
            );
            assert!(input_schema.validate(&json!({ "code": 1 })).is_err());
        }

        #[tokio::test]
        async fn projects_the_model_facing_output_without_the_durable_call_log() {
            let output = json!({
                "status": "completed",
                "executionId": "exec_1",
                "result": { "ok": true },
                "logs": ["hi"],
                "calls": [{ "seq": 0, "args": { "big": "x".repeat(10_000) }, "result": {} }]
            });
            assert_eq!(
                CodemodeTool::to_model_output(&output),
                ModelOutput {
                    kind: "json",
                    value: json!({
                        "status": "completed",
                        "executionId": "exec_1",
                        "result": { "ok": true },
                        "logs": ["hi"]
                    })
                }
            );
            // The persisted output is untouched — UIs keep the audit trail.
            assert_eq!(output["calls"].as_array().unwrap().len(), 1);

            // Sandbox logs are bounded like a result; BigInt never throws.
            // Rust port: `10n` is the codec's BigInt envelope.
            let noisy = CodemodeTool::to_model_output(&json!({
                "status": "completed",
                "executionId": "exec_2",
                "result": encode_bigint("10"),
                "logs": (0..5_000).map(|i| format!("line {i}")).collect::<Vec<_>>()
            }))
            .value;
            assert_eq!(noisy["result"], json!("10"));
            assert!(utf16_len(&json_stringify(&noisy["logs"])) <= 24_000);

            // Rust port: the cycle half of this test is omitted: a `Value`
            // cannot hold a cycle, so "could not be serialized" has no trigger.
        }

        #[tokio::test]
        async fn executes_directly_without_an_ai_sdk_adapter() {
            let stub = Arc::new(MockRuntime {
                begin: Some("exec_direct".to_string()),
                get_execution: Some(None),
                complete: Some(()),
                ..MockRuntime::default()
            });
            let executor = MockExecutor::new(json!("direct result"));
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                Arc::clone(&executor),
                Vec::new(),
            ))
            .unwrap();

            assert_eq!(
                runtime
                    .execute(ProxyToolInput {
                        code: "async () => 42".to_string()
                    })
                    .await,
                Ok(ProxyToolOutput::Completed {
                    execution_id: "exec_direct".to_string(),
                    result: Some(json!("direct result")),
                    logs: None,
                    calls: None,
                })
            );
            assert!(executor.calls.load(Ordering::SeqCst) > 0);
        }

        #[tokio::test]
        async fn searches_and_describes_connectors_without_running_sandbox_code() {
            let stub = Arc::new(MockRuntime {
                list_snippets: Some(vec![snippet(
                    "triage",
                    "Triage open issues",
                    "async () => []",
                )]),
                ..MockRuntime::default()
            });
            let mut descriptors = JsonSchemaToolDescriptors::new();
            descriptors.insert(
                "list_issues".to_string(),
                JsonSchemaToolDescriptor {
                    description: Some("List repository issues".to_string()),
                    input_schema: json!({ "type": "object" }),
                    output_schema: None,
                },
            );
            descriptors.insert(
                "create_issue".to_string(),
                JsonSchemaToolDescriptor {
                    description: Some("Create a repository issue".to_string()),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "title": { "type": "string" } },
                        "required": ["title"]
                    }),
                    output_schema: None,
                },
            );
            let mut annotations = IndexMap::new();
            annotations.insert(
                "create_issue".to_string(),
                ToolAnnotations {
                    requires_approval: Some(true),
                    replay: None,
                },
            );
            let connector = TestConnector::with_description(
                "github",
                Some(ConnectorDescription {
                    name: "github".to_string(),
                    instructions: Some("GitHub issues".to_string()),
                    descriptors,
                    annotations: Some(annotations),
                }),
            );
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                MockExecutor::new(json!("ok")),
                connectors(&[&connector]),
            ))
            .unwrap();

            // `toMatchObject` on the one result: the fields the test names.
            let found = runtime.search("create issue").await.unwrap();
            assert_eq!(found.results.len(), 1);
            assert_eq!(found.results[0].path, "github.create_issue");
            assert_eq!(found.results[0].kind, SearchKind::Method);
            assert_eq!(found.results[0].requires_approval, Some(true));

            let described = runtime.describe("github.create_issue").await.unwrap();
            assert_eq!(described.path, "github.create_issue");
            assert_eq!(
                described.description.as_deref(),
                Some("Create a repository issue")
            );
            assert_eq!(described.requires_approval, Some(true));
            assert_eq!(described.kind, DescribeKind::Method);
            assert_eq!(connector.describes.load(Ordering::SeqCst), 1);
            assert_eq!(stub.calls_of("list_snippets").len(), 2);
        }

        // Rust port: not ported: "executes as a plain tool through AI SDK
        // streamText": it needs the AI SDK and a mock language model; the
        // execute path is covered by "executes directly without an AI SDK
        // adapter".

        #[tokio::test]
        async fn approves_a_paused_execution_using_the_runtimes_executor_and_connectors() {
            let execution = execution("exec_1", "async () => 'approved'", ExecutionStatus::Running);
            let stub = Arc::new(MockRuntime {
                resume: Some(Some(execution.clone())),
                get_execution: Some(Some(execution)),
                complete: Some(()),
                ..MockRuntime::default()
            });
            let executor = MockExecutor::new(json!("approved"));
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                Arc::clone(&executor),
                Vec::new(),
            ))
            .unwrap();

            assert_eq!(
                runtime
                    .approve(CodemodeApproveOptions {
                        execution_id: "exec_1".to_string()
                    })
                    .await,
                Ok(ProxyToolOutput::Completed {
                    execution_id: "exec_1".to_string(),
                    result: Some(json!("approved")),
                    logs: None,
                    calls: Some(Vec::new()),
                })
            );

            assert_eq!(stub.calls_of("resume"), vec![json!(["exec_1"])]);
            assert!(executor.calls.load(Ordering::SeqCst) > 0);
            assert_eq!(
                stub.calls_of("complete"),
                vec![json!(["exec_1", "approved", null])]
            );
        }

        #[tokio::test]
        async fn lists_pending_actions_awaiting_approval() {
            let pending = vec![PendingAction {
                execution_id: "exec_1".to_string(),
                seq: 1,
                connector: "github".to_string(),
                method: "create_issue".to_string(),
                args: Some(json!({ "title": "hi" })),
            }];
            let stub = Arc::new(MockRuntime {
                list_pending: Some(pending.clone()),
                ..MockRuntime::default()
            });
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                MockExecutor::new(json!("ok")),
                Vec::new(),
            ))
            .unwrap();

            assert_eq!(runtime.pending(None).await, Ok(pending));
        }

        #[tokio::test]
        async fn exposes_the_audit_trail_and_snippet_curation_to_the_developer() {
            let executions = vec![execution(
                "exec_2",
                "async () => 2",
                ExecutionStatus::Completed,
            )];
            let saved = snippet("s", "", "");
            let stub = Arc::new(MockRuntime {
                list_executions: Some(executions.clone()),
                save_snippet: Some(saved.clone()),
                list_snippets: Some(vec![saved.clone()]),
                delete_snippet: Some(true),
                ..MockRuntime::default()
            });
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                MockExecutor::new(json!("ok")),
                Vec::new(),
            ))
            .unwrap();

            assert_eq!(runtime.executions(None).await, Ok(executions));
            assert_eq!(
                runtime
                    .save_snippet(
                        "s",
                        SaveSnippetOptions {
                            description: None,
                            input_schema: None,
                            execution_id: "exec_2".to_string(),
                        },
                    )
                    .await,
                Ok(saved.clone())
            );
            assert_eq!(
                stub.calls_of("save_snippet"),
                vec![json!(["s", { "executionId": "exec_2" }])]
            );
            assert_eq!(runtime.snippets().await, Ok(vec![saved]));
            assert_eq!(runtime.delete_snippet("s").await, Ok(true));
        }

        // Rust port: extra tests (not in runtime-handle.test.ts)

        async fn delete_with(
            status: Option<ExecutionStatus>,
            deleted: bool,
        ) -> (Result<bool, String>, Vec<String>) {
            let stub = Arc::new(MockRuntime {
                get_execution: Some(status.map(|s| execution("exec_1", "async () => 1", s))),
                delete_execution: Some(deleted),
                ..MockRuntime::default()
            });
            let connector = TestConnector::named("github");
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                MockExecutor::new(json!("ok")),
                connectors(&[&connector]),
            ))
            .unwrap();
            let result = runtime.delete_execution("exec_1").await;
            (result, connector.events())
        }

        #[tokio::test]
        async fn delete_execution_disposes_connectors_for_a_paused_or_running_run() {
            for status in [ExecutionStatus::Paused, ExecutionStatus::Running] {
                let (result, events) = delete_with(Some(status), true).await;
                assert_eq!(result, Ok(true));
                assert_eq!(events, vec!["dispose github exec_1 Rejected".to_string()]);
            }
        }

        #[tokio::test]
        async fn delete_execution_does_not_dispose_for_a_terminal_or_missing_run() {
            let (result, events) = delete_with(Some(ExecutionStatus::Completed), true).await;
            assert_eq!(result, Ok(true));
            assert!(events.is_empty());

            let (result, events) = delete_with(None, false).await;
            assert_eq!(result, Ok(false));
            assert!(events.is_empty());

            // Nothing was deleted, so nothing is disposed.
            let (result, events) = delete_with(Some(ExecutionStatus::Paused), false).await;
            assert_eq!(result, Ok(false));
            assert!(events.is_empty());
        }

        #[tokio::test]
        async fn descriptions_are_cached_across_searches() {
            let stub = Arc::new(MockRuntime {
                list_snippets: Some(Vec::new()),
                ..MockRuntime::default()
            });
            let (first, second) = (TestConnector::named("a"), TestConnector::named("b"));
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                MockExecutor::new(json!("ok")),
                connectors(&[&first, &second]),
            ))
            .unwrap();

            runtime.search("anything").await.unwrap();
            runtime.search("anything else").await.unwrap();
            runtime.describe("a").await.unwrap();

            assert_eq!(first.describes.load(Ordering::SeqCst), 1);
            assert_eq!(second.describes.load(Ordering::SeqCst), 1);
            assert_eq!(stub.calls_of("list_snippets").len(), 3);
        }

        #[tokio::test]
        async fn execute_reuses_one_tool() {
            let stub = Arc::new(MockRuntime {
                begin: Some("exec_1".to_string()),
                get_execution: Some(None),
                complete: Some(()),
                ..MockRuntime::default()
            });
            let connector = TestConnector::named("github");
            let runtime = create_codemode_runtime(options(
                mock_ctx(&stub),
                MockExecutor::new(json!("ok")),
                connectors(&[&connector]),
            ))
            .unwrap();
            let input = || ProxyToolInput {
                code: "async () => 1".to_string(),
            };

            runtime.execute(input()).await.unwrap();
            runtime.execute(input()).await.unwrap();

            // One tool means one connector setup (`describe`) for both runs.
            assert_eq!(stub.calls_of("begin").len(), 2);
            assert_eq!(connector.describes.load(Ordering::SeqCst), 1);
        }
    }
}
