//! Port of packages/codemode/src/runtime-tests/runtime.test.ts and worker.ts (codemode 0.5.9, 4d40001).
//!
//! End-to-end tests for the durable codemode runtime: a host builds the runtime
//! over a real SQLite facet, runs model-style code in the real QuickJS sandbox,
//! and routes connector calls back through the facet for the
//! replay/approve/pause decision.
//!
//! Rust port: what stands in for what.
//! - `Host` stands in for the `CodemodeTestHost` Durable Object. Each test makes
//!   a fresh one, as `host()` gives a fresh Durable Object.
//! - A `FacetHost` over a fresh temp directory stands in for the Durable
//!   Object's storage (`ctx`). The directory is removed when the `Host` drops.
//! - The real `QuickJsExecutor` stands in for `DynamicWorkerExecutor`.
//! - Direct calls stand in for Workers RPC: a `Host` method is a plain method.
//! - Part 1 holds the first 20 `it`s (lines 84-502). Host methods and connector
//!   state are added with their first user, so the parts that only later tests
//!   need (shaping, `beginOnly`, lifecycle logs, the counters, `noConnectors`)
//!   arrive with part 2.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use ptc::codec::{BinaryKind, encode_codemode_value};
use ptc::connectors::Replay;
use ptc::connectors::base::{ConnectorState, connector_execute, connector_revert};
use ptc::executor_types::BoxFuture;
use ptc::proxy_tool::{FacetHost, get_codemode_runtime};
use ptc::runtime::ToolLogEntryState;
use ptc::{
    CodemodeApproveOptions, CodemodeConnector, CodemodeExpireOptions, CodemodeRejectOptions,
    CodemodeRollbackOptions, CodemodeRuntimeHandle, CodemodeRuntimeToolOptions, ConnectorTool,
    ConnectorTools, CreateCodemodeRuntimeOptions, ExecutionEndStatus, ExecutionState,
    ExecutionStatus, PassEndStatus, PendingAction, ProxyToolInput, ProxyToolOutput,
    QuickJsExecutor, QuickJsExecutorOptions, SaveSnippetOptions, Snippet, ToolDecision,
    ToolLogEntry, TransformResult, create_codemode_runtime,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// ItemsConnector
// ---------------------------------------------------------------------------

/// What the connector's tools have done. Shared with the tool closures through
/// an `Arc`, as the TypeScript class's fields are shared through `this`.
#[derive(Default)]
struct Effects {
    created: Mutex<Vec<Value>>,
    deleted: Mutex<Vec<Value>>,
    notes: Mutex<Vec<String>>,
    // Real executions of `read_counter`, so a re-execution is observable.
    ephemeral_reads: AtomicI64,
    // Per-execution lifecycle tracking — proves the executionId-scoped resource
    // contract: opened once per run on first use, disposed once on a terminal
    // status (never on pause).
    opened: Mutex<Vec<String>>,
    disposed: Mutex<Vec<(String, ExecutionEndStatus)>>,
    // Per-pass lifecycle — on_pass_end fires for EVERY pass, including pauses.
    pass_ends: Mutex<Vec<(String, PassEndStatus)>>,
    // Count real executions so forced-eviction tests can distinguish durable
    // replay from accidentally running a recorded read again.
    list_items_executions: AtomicI64,
    get_bytes_executions: AtomicI64,
}

/// What the tools did, as `sideEffects()` returns it.
struct SideEffects {
    created: Vec<Value>,
    deleted: Vec<Value>,
    notes: Vec<String>,
}

/// A connector with a read, an approval-gated write that can be reverted, and a
/// non-approval write that also has a revert (to verify rollback no longer keys
/// off `requiresApproval`).
#[derive(Default)]
struct ItemsConnector {
    state: ConnectorState,
    effects: Arc<Effects>,
}

// `{ description, execute }` and nothing else: the shape most of worker.ts's
// tools have.
fn tool(description: &str, execute: ptc::connectors::base::ConnectorExecuteFn) -> ConnectorTool {
    ConnectorTool {
        description: Some(description.to_string()),
        input_schema: None,
        output_schema: None,
        requires_approval: false,
        replay: None,
        execute,
        revert: None,
    }
}

impl CodemodeConnector for ItemsConnector {
    fn name(&self) -> String {
        "items".to_string()
    }

    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        let mut tools = ConnectorTools::new();

        let fx = Arc::clone(&self.effects);
        tools.insert(
            "list_items".to_string(),
            tool(
                "List all items.",
                connector_execute(move |_args, _ctx| {
                    let fx = Arc::clone(&fx);
                    async move {
                        fx.list_items_executions.fetch_add(1, Ordering::SeqCst);
                        Ok(Value::Array(fx.created.lock().unwrap().clone()))
                    }
                }),
            ),
        );

        let fx = Arc::clone(&self.effects);
        tools.insert(
            "read_counter".to_string(),
            ConnectorTool {
                // Ephemeral read: result is never stored in the durable log; replay
                // re-executes it. The counter makes re-execution observable.
                replay: Some(Replay::Reexecute),
                ..tool(
                    "Ephemeral read that counts its real executions.",
                    connector_execute(move |_args, _ctx| {
                        let fx = Arc::clone(&fx);
                        async move {
                            let reads = fx.ephemeral_reads.fetch_add(1, Ordering::SeqCst) + 1;
                            Ok(json!({ "reads": reads }))
                        }
                    }),
                )
            },
        );

        let fx = Arc::clone(&self.effects);
        tools.insert(
            "get_bytes".to_string(),
            // Binary result — exercises the storage codec roundtrip through the
            // durable log (record on first pass, replay decoded on resume).
            tool(
                "Return binary data.",
                connector_execute(move |_args, _ctx| {
                    let fx = Arc::clone(&fx);
                    async move {
                        fx.get_bytes_executions.fetch_add(1, Ordering::SeqCst);
                        Ok(encode_codemode_value(
                            BinaryKind::Uint8Array,
                            &[1, 2, 3, 4, 5],
                        ))
                    }
                }),
            ),
        );

        tools.insert(
            "big_result".to_string(),
            tool(
                "Return a result too large for the durable log.",
                connector_execute(|_args, _ctx| async { Ok(Value::String("x".repeat(1_100_000))) }),
            ),
        );

        let fx = Arc::clone(&self.effects);
        tools.insert(
            "session_id".to_string(),
            // Reads the execution context — opens a per-execution "session".
            tool(
                "Return the current execution id.",
                connector_execute(move |_args, ctx| {
                    let fx = Arc::clone(&fx);
                    async move {
                        let execution_id = ctx.map(|ctx| ctx.execution_id).unwrap_or_default();
                        let mut opened = fx.opened.lock().unwrap();
                        if !execution_id.is_empty() && !opened.contains(&execution_id) {
                            opened.push(execution_id.clone());
                        }
                        Ok(json!({ "executionId": execution_id }))
                    }
                }),
            ),
        );

        let created_fx = Arc::clone(&self.effects);
        let revert_fx = Arc::clone(&self.effects);
        tools.insert(
            "create_item".to_string(),
            ConnectorTool {
                requires_approval: true,
                revert: Some(connector_revert(move |_args, result, _ctx| {
                    let fx = Arc::clone(&revert_fx);
                    async move {
                        fx.deleted
                            .lock()
                            .unwrap()
                            .push(result.unwrap_or(Value::Null));
                        Ok(())
                    }
                })),
                ..tool(
                    "Create an item. Requires approval.",
                    connector_execute(move |args, _ctx| {
                        let fx = Arc::clone(&created_fx);
                        async move {
                            let item = args.unwrap_or(Value::Null);
                            let mut created = fx.created.lock().unwrap();
                            created.push(item.clone());
                            Ok(json!({ "id": created.len(), "title": item["title"] }))
                        }
                    }),
                )
            },
        );

        tools.insert(
            "hang".to_string(),
            // Never settles — a program that doesn't await it returns while the
            // call is still pending on the host.
            tool(
                "Never settles.",
                connector_execute(|_args, _ctx| std::future::pending::<Result<Value, String>>()),
            ),
        );

        tools.insert(
            "boom".to_string(),
            // Always fails — exercises the host→sandbox error path: the binding
            // must return an error marker (never reject across RPC) so the run ends
            // "error" without leaving an unhandled rejection on the host.
            tool(
                "Always throws.",
                connector_execute(|_args, _ctx| async { Err("connector boom".to_string()) }),
            ),
        );

        let note_fx = Arc::clone(&self.effects);
        let revert_fx = Arc::clone(&self.effects);
        tools.insert(
            "add_note".to_string(),
            // No approval, but reversible — rollback must still undo it.
            ConnectorTool {
                revert: Some(connector_revert(move |_args, result, _ctx| {
                    let fx = Arc::clone(&revert_fx);
                    async move {
                        let index = result
                            .as_ref()
                            .and_then(|result| result["index"].as_u64())
                            .ok_or("add_note revert: no index in the result")?;
                        fx.notes.lock().unwrap()[index as usize] = "__reverted__".to_string();
                        Ok(())
                    }
                })),
                ..tool(
                    "Add a note immediately (no approval).",
                    connector_execute(move |args, _ctx| {
                        let fx = Arc::clone(&note_fx);
                        async move {
                            let text = args
                                .as_ref()
                                .and_then(|args| args["text"].as_str())
                                .unwrap_or_default()
                                .to_string();
                            let mut notes = fx.notes.lock().unwrap();
                            notes.push(text);
                            Ok(json!({ "index": notes.len() - 1 }))
                        }
                    }),
                )
            },
        );

        Box::pin(async move { Ok(tools) })
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    fn dispose_execution(
        &self,
        execution_id: &str,
        status: ExecutionEndStatus,
    ) -> BoxFuture<'_, ()> {
        self.effects
            .disposed
            .lock()
            .unwrap()
            .push((execution_id.to_string(), status));
        Box::pin(async {})
    }

    fn on_pass_end(&self, execution_id: &str, status: PassEndStatus) -> BoxFuture<'_, ()> {
        self.effects
            .pass_ends
            .lock()
            .unwrap()
            .push((execution_id.to_string(), status));
        Box::pin(async {})
    }
}

// ---------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------

/// A temp directory with a unique name, removed on drop. There is no
/// `tempfile` crate here.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "ptc-runtime-{}-{}-{nanos}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct RunOptions {
    max_executions: Option<i64>,
    name: Option<String>,
}

/// The `Durable Object` host: the facet storage, the connector, and a runtime
/// built fresh for every call.
struct Host {
    ctx: Arc<FacetHost>,
    items: Arc<ItemsConnector>,
    // Declared last, so it drops after `ctx` has closed its databases. An
    // `Arc` so an eviction can hand the directory to the next host.
    dir: Arc<TempDir>,
    // `enableShaping()`: the runtime wraps every completed result.
    shape: AtomicBool,
}

/// What `lifecycle()` returns.
struct Lifecycle {
    opened: Vec<String>,
    disposed: Vec<(String, ExecutionEndStatus)>,
}

/// What `executionCounts()` returns.
struct ExecutionCounts {
    list_items: i64,
    get_bytes: i64,
}

/// What `raceRejectDuringApprovedExecute` returns.
struct RaceOutcome {
    decision: ToolDecision,
    during_execute: Option<ToolLogEntryState>,
    rejected: bool,
    status_after_reject: Option<ExecutionStatus>,
    state_after_reject: Option<ToolLogEntryState>,
    state_final: Option<ToolLogEntryState>,
}

/// A fresh host per test, so executions and state never bleed across tests.
fn host() -> Host {
    Host::over(Arc::new(TempDir::new()))
}

impl Host {
    /// A host with a fresh connector over the facet databases in `dir`.
    fn over(dir: Arc<TempDir>) -> Host {
        Host {
            ctx: Arc::new(FacetHost::directory(dir.0.clone())),
            items: Arc::new(ItemsConnector::default()),
            dir,
            shape: AtomicBool::new(false),
        }
    }

    // Rust port: stands in for `evictDurableObject(stub)`. It drops the host's
    // runtimes, `FacetHost` and connector, then reopens the same directory with
    // a fresh connector, so the instance-only counters and logs start empty
    // while the facet's SQLite state survives. The directory is handed over, not
    // deleted: the `Arc` keeps it alive across the drop.
    fn evict(self) -> Host {
        let dir = Arc::clone(&self.dir);
        drop(self);
        Host::over(dir)
    }

    // Rust port: `#items()`'s `??=` is the connector made in `host()`.
    // `#runtime()` builds a new handle on every call, with a new executor.
    fn runtime(
        &self,
        name: Option<String>,
        max_executions: Option<i64>,
        no_connectors: bool,
    ) -> Arc<dyn CodemodeRuntimeHandle> {
        let items: Arc<dyn CodemodeConnector> = self.items.clone();
        // When set, the runtime wraps every completed result so tests can assert
        // the transformResult hook fires on both the initial run and a resume.
        let transform_result: Option<TransformResult> = if self.shape.load(Ordering::SeqCst) {
            Some(Arc::new(|result: Option<Value>| {
                Box::pin(
                    async move { Ok(Some(json!({ "shaped": result.unwrap_or(Value::Null) }))) },
                )
            }))
        } else {
            None
        };
        create_codemode_runtime(CreateCodemodeRuntimeOptions {
            ctx: Arc::clone(&self.ctx),
            connectors: if no_connectors { vec![] } else { vec![items] },
            executor: Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default())),
            name,
            max_executions,
            transform_result,
        })
        .expect("create the runtime")
    }

    async fn run(&self, code: &str, options: RunOptions) -> ProxyToolOutput {
        let codemode = self
            .runtime(options.name, options.max_executions, false)
            .tool(None)
            .expect("create the tool");
        codemode
            .execute(ProxyToolInput {
                code: code.to_string(),
            })
            .await
            .expect("execute")
    }

    async fn approve(&self, execution_id: &str) -> ProxyToolOutput {
        self.runtime(None, None, false)
            .approve(CodemodeApproveOptions {
                execution_id: execution_id.to_string(),
            })
            .await
            .expect("approve")
    }

    async fn reject(&self, seq: i64, execution_id: &str) -> bool {
        self.runtime(None, None, false)
            .reject(CodemodeRejectOptions {
                seq,
                execution_id: execution_id.to_string(),
            })
            .await
            .expect("reject")
    }

    async fn rollback(&self, execution_id: &str) {
        self.runtime(None, None, false)
            .rollback(CodemodeRollbackOptions {
                execution_id: execution_id.to_string(),
            })
            .await
            .expect("rollback");
    }

    async fn pending(&self, execution_id: Option<&str>) -> Vec<PendingAction> {
        self.runtime(None, None, false)
            .pending(execution_id)
            .await
            .expect("pending")
    }

    fn enable_shaping(&self) {
        self.shape.store(true, Ordering::SeqCst);
    }

    /// Approve via a runtime whose connector set no longer includes "items" —
    /// exercises the recorded-connector-requirements validation on resume.
    async fn approve_without_items(&self, execution_id: &str) -> ProxyToolOutput {
        self.runtime(None, None, true)
            .approve(CodemodeApproveOptions {
                execution_id: execution_id.to_string(),
            })
            .await
            .expect("approve")
    }

    /// Run a snippet by name on a runtime with NO connectors configured.
    async fn run_snippet_without_items(&self, snippet: &str) -> ProxyToolOutput {
        let codemode = self
            .runtime(None, None, true)
            .tool(None)
            .expect("create the tool");
        codemode
            .execute(ProxyToolInput {
                code: format!("async () => await codemode.run({})", json!(snippet)),
            })
            .await
            .expect("execute")
    }

    async fn expire_paused(&self, max_age_ms: i64) -> Vec<String> {
        self.runtime(None, None, false)
            .expire_paused(Some(CodemodeExpireOptions {
                max_age_ms: Some(max_age_ms),
            }))
            .await
            .expect("expire_paused")
    }

    /// Begin an execution directly on the facet and "die" without running a
    /// pass — leaves the row stuck in `running`, like a host crash mid-pass.
    async fn begin_only(&self, code: &str) -> String {
        get_codemode_runtime(&self.ctx, None)
            .expect("get the facet")
            .begin(code, None)
            .await
            .expect("begin")
    }

    fn lifecycle(&self) -> Lifecycle {
        let fx = &self.items.effects;
        Lifecycle {
            opened: fx.opened.lock().unwrap().clone(),
            disposed: fx.disposed.lock().unwrap().clone(),
        }
    }

    fn pass_ends(&self) -> Vec<(String, PassEndStatus)> {
        self.items.effects.pass_ends.lock().unwrap().clone()
    }

    fn execution_counts(&self) -> ExecutionCounts {
        let fx = &self.items.effects;
        ExecutionCounts {
            list_items: fx.list_items_executions.load(Ordering::SeqCst),
            get_bytes: fx.get_bytes_executions.load(Ordering::SeqCst),
        }
    }

    async fn executions(&self, name: Option<&str>) -> Vec<ExecutionState> {
        self.runtime(name.map(str::to_string), None, false)
            .executions(None)
            .await
            .expect("executions")
    }

    async fn delete_execution(&self, id: &str) -> bool {
        self.runtime(None, None, false)
            .delete_execution(id)
            .await
            .expect("delete_execution")
    }

    /// The model-facing description of the execute tool.
    fn tool_description(&self, connector_hints: Option<IndexMap<String, String>>) -> String {
        self.runtime(None, None, false)
            .tool(Some(CodemodeRuntimeToolOptions {
                description: None,
                connector_hints,
            }))
            .expect("create the tool")
            .description
    }

    async fn save_snippet(&self, name: &str, description: &str, execution_id: &str) -> Snippet {
        self.runtime(None, None, false)
            .save_snippet(
                name,
                SaveSnippetOptions {
                    description: Some(description.to_string()),
                    input_schema: None,
                    execution_id: execution_id.to_string(),
                },
            )
            .await
            .expect("save_snippet")
    }

    async fn snippets(&self) -> Vec<Snippet> {
        self.runtime(None, None, false)
            .snippets()
            .await
            .expect("snippets")
    }

    fn side_effects(&self) -> SideEffects {
        let fx = &self.items.effects;
        SideEffects {
            created: fx.created.lock().unwrap().clone(),
            deleted: fx.deleted.lock().unwrap().clone(),
            notes: fx.notes.lock().unwrap().clone(),
        }
    }

    /// Drive the facet directly to reproduce the approve→execute→reject race at the
    /// decision boundary: once an approved action is decided for execution it must
    /// be "executing" (not "pending"), so a concurrent reject() no-ops rather than
    /// reverting an action already running on the host.
    async fn race_reject_during_approved_execute(&self) -> RaceOutcome {
        let facet = get_codemode_runtime(&self.ctx, None).expect("get the facet");
        let id = facet.begin("async () => {}", None).await.expect("begin");
        let args = json!({ "title": "race" });
        let entry_state = |state: Option<ExecutionState>| {
            state
                .and_then(|state| state.log.into_iter().next().flatten())
                .map(|entry| entry.state)
        };

        // First pass: the approval-gated call pauses.
        facet
            .decide(&id, 0, "items", "create_item", Some(&args), true, false)
            .await
            .expect("decide");
        // Approve → resume returns the run to "running".
        facet.resume(&id).await.expect("resume");
        // Replay reaches the approved call: it must transition to "executing".
        let decision = facet
            .decide(&id, 0, "items", "create_item", Some(&args), true, false)
            .await
            .expect("decide");
        let during_execute = entry_state(facet.get_execution(&id).await.expect("get_execution"));
        // A concurrent reject lands during execution: must no-op.
        let rejected = facet.reject(0, &id).await.expect("reject");
        let after_reject = facet.get_execution(&id).await.expect("get_execution");
        let status_after_reject = after_reject.as_ref().map(|state| state.status);
        let state_after_reject = entry_state(after_reject);
        // Execution finishes and records its result.
        facet
            .record_result(&id, 0, Some(&json!({ "id": 1 })))
            .await
            .expect("record_result");
        let state_final = entry_state(facet.get_execution(&id).await.expect("get_execution"));

        RaceOutcome {
            decision,
            during_execute,
            rejected,
            status_after_reject,
            state_after_reject,
            state_final,
        }
    }
}

// ---------------------------------------------------------------------------
// Assertion helpers
// ---------------------------------------------------------------------------

// Rust port: `expect(out.status).toBe("paused"); if (out.status !== "paused")
// return;` becomes one of these. A match that fails the test on the wrong
// variant, since a silent return would hide a failure. The same goes for
// `if (out.status === "completed") expect(...)`, which every test pairs with
// an `expect(out.status).toBe("completed")`.
type Calls = Option<Vec<Option<ToolLogEntry>>>;

fn paused(out: ProxyToolOutput) -> (String, Vec<PendingAction>, Calls) {
    match out {
        ProxyToolOutput::Paused {
            execution_id,
            pending,
            calls,
        } => (execution_id, pending, calls),
        other => panic!("expected status paused, got {other:?}"),
    }
}

fn completed(out: ProxyToolOutput) -> (String, Option<Value>, Calls) {
    match out {
        ProxyToolOutput::Completed {
            execution_id,
            result,
            calls,
            ..
        } => (execution_id, result, calls),
        other => panic!("expected status completed, got {other:?}"),
    }
}

fn errored(out: ProxyToolOutput) -> (String, String) {
    match out {
        ProxyToolOutput::Error {
            execution_id,
            error,
            ..
        } => (execution_id, error),
        other => panic!("expected status error, got {other:?}"),
    }
}

/// `toMatchObject`: every key of `expected` matches, recursively; other keys of
/// `actual` are ignored. Anything but an object must be equal.
fn assert_match_object(actual: &Value, expected: &Value) {
    fn matches(actual: &Value, expected: &Value) -> bool {
        match (actual, expected) {
            (Value::Object(actual), Value::Object(expected)) => expected
                .iter()
                .all(|(key, value)| actual.get(key).is_some_and(|a| matches(a, value))),
            _ => actual == expected,
        }
    }
    assert!(
        matches(actual, expected),
        "expected {actual} to match object {expected}"
    );
}

mod codemode_durable_runtime_e2e {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_a_read_only_connector_call_to_completion_over_real_rpc() {
        let h = host();
        let out = h
            .run(
                "async () => await items.list_items()",
                RunOptions::default(),
            )
            .await;

        let (_, result, _) = completed(out);
        assert_eq!(result, Some(json!([])));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn names_the_connector_globals_and_renders_hints_in_the_tool_description() {
        let h = host();

        let plain = h.tool_description(None);
        assert!(plain.contains("The ONLY globals are `items` and `codemode`"));
        assert!(plain.contains("- `items`"));

        let hinted = h.tool_description(Some(IndexMap::from([(
            "items".to_string(),
            "manage the item store".to_string(),
        )])));
        assert!(hinted.contains("- `items` — manage the item store"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn appends_the_available_globals_to_a_sandbox_reference_error() {
        let h = host();
        let out = h
            .run(
                r#"async () => await host.writeFile({ path: "/a.txt" })"#,
                RunOptions::default(),
            )
            .await;

        let (_, error) = errored(out);
        assert!(error.contains("host is not defined"));
        assert!(
            error.contains("the only globals available in the sandbox are: items, codemode"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pauses_on_an_approval_gated_action_then_resumes_on_approve() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "hello" })"#,
                RunOptions::default(),
            )
            .await;

        let (execution_id, pending, _) = paused(first);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].connector, "items");
        assert_eq!(pending[0].method, "create_item");
        assert_eq!(pending[0].args, Some(json!({ "title": "hello" })));

        // Not applied yet.
        assert_eq!(h.side_effects().created, Vec::<Value>::new());

        let resumed = h.approve(&execution_id).await;
        let (_, result, _) = completed(resumed);
        assert_match_object(
            &result.expect("a result"),
            &json!({ "id": 1, "title": "hello" }),
        );
        // Applied exactly once.
        assert_eq!(h.side_effects().created, vec![json!({ "title": "hello" })]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn echoes_the_tool_call_log_on_the_output_across_pause_and_completion() {
        let h = host();
        let code = r#"async () => {
      const before = await items.list_items();
      const created = await items.create_item({ title: "logged" });
      return { beforeCount: before.length, created };
    }"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, calls) = paused(first);

        // The paused output carries the log so far: the applied read and the
        // pending approval-gated action, with args and states.
        let calls = calls.expect("calls");
        assert_eq!(calls.len(), 2);
        let call = calls[0].as_ref().expect("call 0");
        assert_eq!(call.connector, "items");
        assert_eq!(call.method, "list_items");
        assert!(!call.requires_approval);
        assert_eq!(call.state, ToolLogEntryState::Applied);
        let call = calls[1].as_ref().expect("call 1");
        assert_eq!(call.connector, "items");
        assert_eq!(call.method, "create_item");
        assert_eq!(call.args, Some(json!({ "title": "logged" })));
        assert!(call.requires_approval);
        assert_eq!(call.state, ToolLogEntryState::Pending);

        let resumed = h.approve(&execution_id).await;
        let (_, _, calls) = completed(resumed);
        let calls = calls.expect("calls");
        assert_eq!(calls.len(), 2);
        let call = calls[1].as_ref().expect("call 1");
        assert_eq!(call.method, "create_item");
        assert_eq!(call.state, ToolLogEntryState::Applied);
        assert_match_object(
            call.result.as_ref().expect("a result"),
            &json!({ "id": 1, "title": "logged" }),
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replays_prior_reads_from_the_log_instead_of_re_executing_them() {
        let h = host();
        // A read before the approval pause. On resume the read must NOT run again.
        let code = r#"async () => {
      const before = await items.list_items();
      const created = await items.create_item({ title: "x" });
      return { beforeCount: before.length, created };
    }"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, _) = paused(first);

        let resumed = h.approve(&execution_id).await;
        let (_, result, _) = completed(resumed);
        // list_items replayed its original (empty) result, even though
        // create_item has since mutated state.
        assert_match_object(&result.expect("a result"), &json!({ "beforeCount": 0 }));
        assert_eq!(h.side_effects().created, vec![json!({ "title": "x" })]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejecting_a_pending_action_ends_the_execution_without_applying_it() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "nope" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, pending, _) = paused(first);

        assert!(h.reject(pending[0].seq, &execution_id).await);

        assert_eq!(h.side_effects().created, Vec::<Value>::new());
        let execs = h.executions(None).await;
        let exec = execs.iter().find(|e| e.id == execution_id);
        assert_eq!(exec.map(|e| e.status), Some(ExecutionStatus::Rejected));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_to_approve_a_terminal_run_never_re_offering_a_rejected_action() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "nope" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, pending, _) = paused(first);

        h.reject(pending[0].seq, &execution_id).await;

        // Approving a now-rejected run must NOT revive it (which would re-offer the
        // rejected action for approval or re-run its code). It returns an error
        // outcome and leaves the run terminal.
        let resumed = h.approve(&execution_id).await;
        let (_, error) = errored(resumed);
        assert!(error.contains("not paused"), "{error}");

        // No new pending action was created and no side effect leaked through.
        assert_eq!(h.pending(None).await.len(), 0);
        assert_eq!(h.side_effects().created, Vec::<Value>::new());
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id);
        assert_eq!(exec.map(|e| e.status), Some(ExecutionStatus::Rejected));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rolls_back_applied_actions_in_reverse_including_non_approval_writes() {
        let h = host();
        // add_note (no approval) runs immediately; create_item pauses.
        let code = r#"async () => {
      await items.add_note({ text: "first" });
      return await items.create_item({ title: "second" });
    }"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, _) = paused(first);
        let resumed = h.approve(&execution_id).await;
        completed(resumed);

        let fx = h.side_effects();
        assert_eq!(fx.created, vec![json!({ "title": "second" })]);
        assert_eq!(fx.notes, vec!["first".to_string()]);

        h.rollback(&execution_id).await;

        let fx = h.side_effects();
        // create_item reverted (its result pushed to deleted), note reverted.
        assert_eq!(fx.deleted, vec![json!({ "id": 1, "title": "second" })]);
        assert_eq!(fx.notes, vec!["__reverted__".to_string()]);

        // The rollback is reflected in the execution status (not left "completed").
        let execs = h.executions(None).await;
        assert_eq!(
            execs
                .iter()
                .find(|e| e.id == execution_id)
                .map(|e| e.status),
            Some(ExecutionStatus::RolledBack)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn does_not_apply_anything_when_model_code_swallows_the_pause() {
        let h = host();
        // The model wraps the approval-gated call in try/catch and keeps going,
        // attempting a second write. The runtime's terminal-state guard must stop
        // every further call, so nothing is applied and the run still pauses.
        let code = r#"async () => {
      try {
        await items.create_item({ title: "one" });
      } catch (e) {
        // swallow the pause and try to do more
      }
      try {
        await items.create_item({ title: "two" });
      } catch (e) {}
      return "done";
    }"#;
        let out = h.run(code, RunOptions::default()).await;

        let (_, pending, _) = paused(out);
        // Only the first action is pending; the swallowed-and-retried call never
        // got logged or applied.
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].method, "create_item");
        assert_eq!(h.side_effects().created, Vec::<Value>::new());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn aggregates_pending_actions_across_concurrent_paused_executions() {
        let h = host();
        let a = h
            .run(
                r#"async () => await items.create_item({ title: "A" })"#,
                RunOptions::default(),
            )
            .await;
        let b = h
            .run(
                r#"async () => await items.create_item({ title: "B" })"#,
                RunOptions::default(),
            )
            .await;
        paused(a);
        paused(b);

        // pending() with no executionId must surface BOTH paused runs, not just
        // whichever was started last.
        let pending = h.pending(None).await;
        assert_eq!(pending.len(), 2);
        let mut titles: Vec<String> = pending
            .iter()
            .map(|p| {
                p.args.as_ref().expect("args")["title"]
                    .as_str()
                    .expect("a title")
                    .to_string()
            })
            .collect();
        titles.sort();
        assert_eq!(titles, vec!["A".to_string(), "B".to_string()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn detects_replay_divergence_when_approval_call_args_change_across_runs() {
        let h = host();
        // Math.random() is NOT wrapped in a step, so the recorded args differ on
        // resume → the runtime must refuse rather than silently apply stale args.
        let code = r#"async () => await items.create_item({ title: "t" + Math.random() })"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, _) = paused(first);

        let resumed = h.approve(&execution_id).await;
        let (_, error) = errored(resumed);
        assert!(error.to_lowercase().contains("divergence"), "{error}");
        // Nothing applied.
        assert_eq!(h.side_effects().created, Vec::<Value>::new());

        // The diverged run ended as "error" but its log still carries the original
        // "pending" entry. That entry is NOT actionable (approve is a no-op now), so
        // it must not surface in the approval queue — neither aggregated nor scoped.
        assert_eq!(h.pending(None).await, Vec::<PendingAction>::new());
        assert_eq!(
            h.pending(Some(&execution_id)).await,
            Vec::<PendingAction>::new()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codemode_step_makes_nondeterministic_work_replay_safe() {
        let h = host();
        // Same shape as the divergence test, but the random value is captured in a
        // step, so it replays identically and the approval call's args match.
        let code = r#"async () => {
      const r = await codemode.step("rand", () => Math.random());
      return await items.create_item({ title: "t" + r });
    }"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, _) = paused(first);

        let resumed = h.approve(&execution_id).await;
        completed(resumed);
        assert_eq!(h.side_effects().created.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reject_racing_an_approved_actions_execution_no_ops_no_revert_mid_run() {
        let h = host();
        let r = h.race_reject_during_approved_execute().await;

        // The approved call is decided for execution and marked "executing" before
        // decide() returns, closing the window a concurrent reject could exploit.
        assert!(
            matches!(r.decision, ToolDecision::Execute { .. }),
            "{:?}",
            r.decision
        );
        assert_eq!(r.during_execute, Some(ToolLogEntryState::Executing));
        // The racing reject sees "executing", so it no-ops and leaves the run alone.
        assert!(!r.rejected);
        assert_eq!(r.status_after_reject, Some(ExecutionStatus::Running));
        assert_eq!(r.state_after_reject, Some(ToolLogEntryState::Executing));
        // The action records normally — it was applied, not reverted.
        assert_eq!(r.state_final, Some(ToolLogEntryState::Applied));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_throwing_connector_tool_ends_the_run_as_error_without_rejecting_across_rpc() {
        let h = host();
        // boom() fails on the host. The binding must surface that as an error
        // marker (not an RPC rejection), so the run ends "error" with the message
        // and — crucially — the test completes without an unhandled rejection.
        let out = h
            .run(
                r#"async () => { await items.boom(); return "unreachable"; }"#,
                RunOptions::default(),
            )
            .await;

        let (execution_id, error) = errored(out);
        assert!(error.contains("connector boom"), "{error}");
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id);
        assert_eq!(exec.map(|e| e.status), Some(ExecutionStatus::Error));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_two_executions_concurrently_without_clobbering_each_other() {
        let h = host();
        // Rust port: `Promise.all` is `tokio::join!`.
        let (a, b) = tokio::join!(
            h.run(
                r#"async () => { await items.list_items(); return "A"; }"#,
                RunOptions::default()
            ),
            h.run(
                r#"async () => { await items.list_items(); return "B"; }"#,
                RunOptions::default()
            )
        );

        let (_, a, _) = completed(a);
        let (_, b, _) = completed(b);
        let mut results: Vec<Value> = [a, b]
            .into_iter()
            .map(|result| result.unwrap_or(Value::Null))
            .collect();
        results.sort_by_key(|value| value.as_str().unwrap_or_default().to_string());
        assert_eq!(results, vec![json!("A"), json!("B")]);

        let execs = h.executions(None).await;
        let completed_count = execs
            .iter()
            .filter(|e| e.status == ExecutionStatus::Completed)
            .count();
        assert!(completed_count >= 2);
        // Distinct execution ids.
        let ids: std::collections::HashSet<&str> = execs.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids.len(), execs.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retains_only_the_newest_terminal_executions_auto_prune() {
        let h = host();
        for i in 0..5 {
            let out = h
                .run(
                    &format!("async () => {i}"),
                    RunOptions {
                        max_executions: Some(2),
                        name: None,
                    },
                )
                .await;
            completed(out);
        }
        let execs = h.executions(None).await;
        // At most `maxExecutions` terminal + the just-finished current.
        assert!(execs.len() <= 3, "{} executions", execs.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saves_a_completed_run_as_a_snippet_and_re_runs_it() {
        let h = host();
        let out = h
            .run(
                r#"async (input) => "ran:" + (input ?? "none")"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = completed(out);

        // The completed output carries the execution id — no need to guess "newest".
        h.save_snippet("greet", "says hi", &execution_id).await;
        let snippets = h.snippets().await;
        assert!(snippets.iter().any(|s| s.name == "greet"));

        let reuse = h
            .run(
                r#"async () => await codemode.run("greet", "world")"#,
                RunOptions::default(),
            )
            .await;
        let (_, result, _) = completed(reuse);
        assert_eq!(result, Some(json!("ran:world")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn re_runs_a_snippet_saved_from_fenced_or_statement_style_code() {
        let h = host();

        // Markdown-fenced model output: valid at run time (the executor normalizes
        // it) but the raw fenced text is what gets stored on the snippet.
        let fenced = "```ts\nasync () => { return 42; }\n```";
        let a = h.run(fenced, RunOptions::default()).await;
        let (a_id, a_result, _) = completed(a);
        assert_eq!(a_result, Some(json!(42)));
        h.save_snippet("answer", "returns the answer", &a_id).await;

        // A statement block (no arrow wrapper, top-level return) — also only valid
        // after normalization.
        let block = "const list = await items.list_items();\nreturn list.length;";
        let b = h.run(block, RunOptions::default()).await;
        let (b_id, _, _) = completed(b);
        h.save_snippet("count", "counts items", &b_id).await;

        // Re-running each snippet must normalize the stored raw code before
        // embedding it as an expression — otherwise the wrapper is a syntax error.
        let via_answer = h
            .run(
                r#"async () => await codemode.run("answer")"#,
                RunOptions::default(),
            )
            .await;
        let (_, result, _) = completed(via_answer);
        assert_eq!(result, Some(json!(42)));

        let via_count = h
            .run(
                r#"async () => await codemode.run("count")"#,
                RunOptions::default(),
            )
            .await;
        let (_, result, _) = completed(via_count);
        assert_eq!(result, Some(json!(0)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deletes_an_execution_from_the_audit_trail() {
        let h = host();
        h.run("async () => 1", RunOptions::default()).await;
        let before = h.executions(None).await;
        assert!(!before.is_empty());
        let id = before[0].id.clone();
        assert!(h.delete_execution(&id).await);
        let after = h.executions(None).await;
        assert!(after.iter().all(|e| e.id != id));
    }

    // -----------------------------------------------------------------------
    // Per-execution connector lifecycle (acquire/dispose across pause/resume)
    // -----------------------------------------------------------------------

    fn disposed(id: &str, status: ExecutionEndStatus) -> (String, ExecutionEndStatus) {
        (id.to_string(), status)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn threads_the_execution_id_into_a_tools_execute_context() {
        let h = host();
        let out = h
            .run(
                "async () => await items.session_id()",
                RunOptions::default(),
            )
            .await;

        let (execution_id, result, _) = completed(out);
        // The id the tool saw equals the run's execution id.
        assert_eq!(result, Some(json!({ "executionId": execution_id })));
        assert!(h.lifecycle().opened.contains(&execution_id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disposes_connectors_once_when_a_run_completes() {
        let h = host();
        let out = h
            .run(
                "async () => await items.session_id()",
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = completed(out);

        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Completed)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn does_not_dispose_while_paused_then_disposes_on_approve() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "hello" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        // Paused is not terminal — the resource must stay open for the resume.
        assert_eq!(h.lifecycle().disposed, vec![]);

        let resumed = h.approve(&execution_id).await;
        completed(resumed);

        // Disposed exactly once, on the terminal (completed) transition.
        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Completed)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disposes_with_rejected_when_a_pending_action_is_rejected() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "nope" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, pending, _) = paused(first);

        assert_eq!(h.lifecycle().disposed, vec![]);

        h.reject(pending[0].seq, &execution_id).await;

        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Rejected)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn does_not_dispose_on_a_stale_reject_that_doesnt_terminate_the_run() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "stale" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        // A seq that isn't pending (no such entry) — reject is a no-op, so the run
        // stays paused/resumable and its resources must NOT be torn down. The
        // no-op is reported to the caller so it doesn't claim the run was
        // rejected.
        assert!(!h.reject(999, &execution_id).await);
        assert_eq!(h.lifecycle().disposed, vec![]);

        // The run is still live: approving it completes normally.
        let resumed = h.approve(&execution_id).await;
        completed(resumed);
        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Completed)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disposes_with_rolled_back_after_a_rollback_reverts_effects() {
        let h = host();
        let out = h
            .run(
                r#"async () => await items.add_note({ text: "hi" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = completed(out);

        // Completed first, so dispose fired once with "completed".
        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Completed)]
        );

        h.rollback(&execution_id).await;

        // Rollback is a second terminal transition — dispose fires again.
        assert_eq!(
            h.lifecycle().disposed,
            vec![
                disposed(&execution_id, ExecutionEndStatus::Completed),
                disposed(&execution_id, ExecutionEndStatus::RolledBack)
            ]
        );
    }

    // -----------------------------------------------------------------------
    // onPassEnd — per-pass lifecycle (fires on pause too, before dispose)
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn fires_on_pass_end_for_every_pass_including_the_pause() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "hi" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        // The pausing pass ended — on_pass_end fired with "paused", while
        // dispose_execution (terminal-only) did not.
        assert_eq!(
            h.pass_ends(),
            vec![(execution_id.clone(), PassEndStatus::Paused)]
        );
        assert_eq!(h.lifecycle().disposed, vec![]);

        let resumed = h.approve(&execution_id).await;
        completed(resumed);

        assert_eq!(
            h.pass_ends(),
            vec![
                (execution_id.clone(), PassEndStatus::Paused),
                (execution_id.clone(), PassEndStatus::Completed)
            ]
        );
    }

    // -----------------------------------------------------------------------
    // Ephemeral tools (replay: "reexecute") — results stay out of the log
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn re_executes_ephemeral_reads_on_replay_instead_of_replaying_a_result() {
        let h = host();
        let code = r#"async () => {
      const r = await items.read_counter();
      await items.create_item({ title: "t" });
      return r;
    }"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, _) = paused(first);

        let resumed = h.approve(&execution_id).await;
        let (_, result, _) = completed(resumed);
        // The read ran twice (once per pass) — the resumed pass re-executed it
        // and saw the fresh value rather than a replayed one.
        assert_eq!(result, Some(json!({ "reads": 2 })));

        // The durable log never stored the ephemeral result.
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id)
            .expect("the execution");
        let entry = exec
            .log
            .iter()
            .flatten()
            .find(|e| e.method == "read_counter")
            .expect("the read_counter entry");
        assert_eq!(entry.state, ToolLogEntryState::Applied);
        assert_eq!(entry.result, None);
        assert_eq!(entry.ephemeral, Some(true));
    }

    // -----------------------------------------------------------------------
    // Storage codec — binary results round-trip through the durable log
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn replays_a_binary_result_from_the_log_intact_after_a_pause() {
        let h = host();
        let code = r#"async () => {
      const bytes = await items.get_bytes();
      await items.create_item({ title: "b" });
      return { isBytes: bytes instanceof Uint8Array, values: Array.from(bytes) };
    }"#;
        let first = h.run(code, RunOptions::default()).await;
        let (execution_id, _, _) = paused(first);

        // On resume, get_bytes is REPLAYED from the durable log (not re-executed)
        // — the stored value must decode back to a real Uint8Array.
        let resumed = h.approve(&execution_id).await;
        let (_, result, _) = completed(resumed);
        assert_eq!(
            result,
            Some(json!({ "isBytes": true, "values": [1, 2, 3, 4, 5] }))
        );
    }

    // -----------------------------------------------------------------------
    // Durable-log size guard — oversized values fail with an actionable error
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn fails_a_run_whose_recorded_call_result_exceeds_the_durable_limit() {
        let h = host();
        let out = h
            .run(
                "async () => { const r = await items.big_result(); return r.length; }",
                RunOptions::default(),
            )
            .await;

        let (execution_id, error) = errored(out);
        assert!(error.contains("too large to record durably"), "{error}");
        assert!(
            error.contains("Write large data to a file or workspace"),
            "{error}"
        );
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id);
        assert_eq!(exec.map(|e| e.status), Some(ExecutionStatus::Error));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keeps_a_completed_run_whose_final_result_is_oversized_audit_placeholder() {
        let h = host();
        // No connector call records the big value — only the final result is big.
        // Replay never needs the final result, so the run completes and the audit
        // trail stores a placeholder note instead.
        let out = h
            .run(
                r#"async () => "y".repeat(1_100_000)"#,
                RunOptions::default(),
            )
            .await;

        let (execution_id, result, _) = completed(out);
        // The model still gets the real result.
        assert_eq!(
            result
                .as_ref()
                .and_then(Value::as_str)
                .map(|s| s.encode_utf16().count()),
            Some(1_100_000)
        );
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id)
            .expect("the execution");
        assert_eq!(exec.status, ExecutionStatus::Completed);
        let audit = exec
            .result
            .as_ref()
            .and_then(Value::as_str)
            .expect("a string result");
        assert!(
            audit.contains("result omitted from the audit trail"),
            "{audit}"
        );
    }

    // -----------------------------------------------------------------------
    // expirePaused — stale awaiting-approval runs get reclaimed
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn expires_stale_paused_runs_and_disposes_their_resources() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "stale" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        // A young pause is not touched.
        assert_eq!(h.expire_paused(60_000).await, Vec::<String>::new());
        assert_eq!(h.lifecycle().disposed, vec![]);

        // Rust port: sleep 2 ms so the run's `updated_at` is strictly before the
        // cutoff `now - 0` (the sweep compares `updated_at < cutoff`).
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        // maxAgeMs 0 → everything paused is stale.
        assert_eq!(h.expire_paused(0).await, vec![execution_id.clone()]);

        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id)
            .expect("the execution");
        assert_eq!(exec.status, ExecutionStatus::Rejected);
        let error = exec.error.expect("an error");
        assert!(error.contains("Expired awaiting approval"), "{error}");
        assert_eq!(h.pending(None).await, Vec::<PendingAction>::new());
        // Per-execution resources were reclaimed.
        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Rejected)]
        );
        // The expired run cannot be revived.
        let revived = h.approve(&execution_id).await;
        errored(revived);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expires_a_stale_running_run_left_behind_by_a_dead_host() {
        let h = host();
        let id = h.begin_only("async () => 1").await;

        // A fresh running run is not touched.
        assert_eq!(h.expire_paused(60_000).await, Vec::<String>::new());

        // Rust port: sleep 2 ms so `updated_at < now - 0` holds (see above).
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        assert_eq!(h.expire_paused(0).await, vec![id.clone()]);
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == id)
            .expect("the execution");
        assert_eq!(exec.status, ExecutionStatus::Error);
        let error = exec.error.expect("an error");
        assert!(error.contains("Expired while running"), "{error}");

        // The flip is conditional on the observed status — a second sweep no-ops.
        assert_eq!(h.expire_paused(0).await, Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_non_terminal_execution_disposes_its_connector_resources() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "delete-me" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        assert_eq!(h.lifecycle().disposed, vec![]);
        assert!(h.delete_execution(&execution_id).await);

        // The paused run's resources (e.g. a browser session) were not leaked.
        assert_eq!(
            h.lifecycle().disposed,
            vec![disposed(&execution_id, ExecutionEndStatus::Rejected)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_oversized_execution_code_with_a_model_actionable_error() {
        let h = host();
        let out = h
            .run(
                &format!(
                    "async () => {{ /* {} */ return 1; }}",
                    "x".repeat(1_000_001)
                ),
                RunOptions::default(),
            )
            .await;
        let (_, error) = errored(out);
        assert!(error.contains("too large to record durably"), "{error}");
        // Nothing was recorded for it.
        assert_eq!(h.executions(None).await.len(), 0);
    }

    // -----------------------------------------------------------------------
    // Runtime identity — explicit name, connector requirements as data
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn keeps_histories_separate_across_runtime_names() {
        let h = host();
        h.run(r#"async () => "default""#, RunOptions::default())
            .await;
        h.run(
            r#"async () => "other""#,
            RunOptions {
                max_executions: None,
                name: Some("other".to_string()),
            },
        )
        .await;

        let default_execs = h.executions(None).await;
        let other_execs = h.executions(Some("other")).await;
        assert_eq!(default_execs.len(), 1);
        assert_eq!(other_execs.len(), 1);
        assert_eq!(default_execs[0].result, Some(json!("default")));
        assert_eq!(other_execs[0].result, Some(json!("other")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn records_connector_requirements_and_refuses_to_resume_without_them() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "needs items" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id)
            .expect("the execution");
        assert_eq!(exec.connectors, Some(vec!["items".to_string()]));

        // Same runtime name, but the connector set no longer has "items" — the
        // resume must fail with a clear error instead of diverging mid-replay.
        let resumed = h.approve_without_items(&execution_id).await;
        let (_, error) = errored(resumed);
        assert!(
            error.contains(r#"requires connector(s) "items""#),
            "{error}"
        );

        // Still paused — the failed resume didn't consume or corrupt the run.
        let after = h.approve(&execution_id).await;
        completed(after);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_to_run_a_snippet_whose_connectors_are_missing() {
        let h = host();
        let out = h
            .run(
                "async () => (await items.list_items()).length",
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = completed(out);
        h.save_snippet("counter", "counts", &execution_id).await;

        let snippet = h
            .snippets()
            .await
            .into_iter()
            .find(|s| s.name == "counter")
            .expect("the snippet");
        assert_eq!(snippet.connectors, Some(vec!["items".to_string()]));

        let reuse = h.run_snippet_without_items("counter").await;
        // The snippet refusal surfaces as the snippet-run's value (an error
        // object), so the outer run completes with that explanation.
        let (_, result, _) = completed(reuse);
        let result = result.expect("a result");
        let error = result["error"].as_str().expect("an error string");
        assert!(
            error.contains(r#"requires connector(s) "items""#),
            "{error}"
        );
    }

    // -----------------------------------------------------------------------
    // transformResult — reshape the model-facing result (run + resume)
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn applies_transform_result_to_the_result_on_both_run_and_resume() {
        let h = host();
        h.enable_shaping();

        // Initial run: a completed read is shaped.
        let read = h
            .run(
                "async () => await items.list_items()",
                RunOptions::default(),
            )
            .await;
        let (_, result, _) = completed(read);
        assert_eq!(result, Some(json!({ "shaped": [] })));

        // Resume after approval: the result is shaped on the resume pass too.
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "z" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);

        let resumed = h.approve(&execution_id).await;
        let (_, result, _) = completed(resumed);
        assert_eq!(result, Some(json!({ "shaped": { "id": 1, "title": "z" } })));

        // The raw (unshaped) result is preserved on the execution audit trail.
        let execs = h.executions(None).await;
        let rec = execs.iter().find(|e| e.id == execution_id);
        assert_eq!(
            rec.and_then(|e| e.result.clone()),
            Some(json!({ "id": 1, "title": "z" }))
        );
    }

    // -----------------------------------------------------------------------
    // Unawaited connector calls — the sandbox must not outlive the execution
    // -----------------------------------------------------------------------

    // Rust port: adapted. Code Mode's test also counted the connector
    // `RpcTarget`s the sandbox released (`trackConnectorReleases`,
    // `connectorReleases`): a Dynamic Worker counts as in-flight while it has an
    // outstanding call to the host, so a program that returned without awaiting
    // a connector call could leave its sandbox in flight for the life of the
    // Durable Object, until the eleventh run failed with "Dynamic worker
    // concurrency limit exceeded". That release counting is Workers-only and is
    // dropped. `ExecutionGate` covers the same risk here. The runs and the
    // disposal checks are kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn does_not_keep_the_sandbox_in_flight_when_a_program_returns_with_a_connector_call_pending()
     {
        let h = host();

        let runs: i64 = 12;
        for i in 0..runs {
            let out = h
                .run(
                    &format!(r#"async () => {{ items.hang({{ x: "slow" }}); return {i}; }}"#),
                    RunOptions::default(),
                )
                .await;
            let (_, result, _) = completed(out);
            assert_eq!(result, Some(json!(i)));
        }

        // The terminal runs were still disposed exactly once each.
        let disposed = h.lifecycle().disposed;
        assert_eq!(disposed.len(), runs as usize);
        assert!(
            disposed
                .iter()
                .all(|(_, status)| *status == ExecutionEndStatus::Completed)
        );
    }

    // Rust port: extra tests (not in runtime.test.ts)

    #[tokio::test(flavor = "multi_thread")]
    async fn completes_with_a_bigint_result_and_shows_the_model_its_digits() {
        let h = host();
        let out = h.run("async () => 10n", RunOptions::default()).await;

        let output = serde_json::to_value(&out).expect("serialize the output");
        assert_eq!(output["status"], "completed");
        assert_eq!(output["result"], ptc::codec::encode_bigint("10"));
        let model = ptc::proxy_tool::CodemodeTool::to_model_output(&output);
        assert_eq!(model.value["result"], json!("10"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shows_the_model_a_binary_result_as_json_stringify_does() {
        let h = host();
        let out = h
            .run(
                "async () => ({ b: new Uint8Array([1, 2]), buf: new ArrayBuffer(2), n: [3n] })",
                RunOptions::default(),
            )
            .await;

        let output = serde_json::to_value(&out).expect("serialize the output");
        let model = ptc::proxy_tool::CodemodeTool::to_model_output(&output);
        assert_eq!(
            model.value["result"],
            json!({"b": {"0": 1, "1": 2}, "buf": {}, "n": ["3"]})
        );
    }
}

// Rust port: the stand-in for `evictDurableObject(stub)` is `Host::evict`. It
// drops the host's runtimes, `FacetHost` and connector, then builds a new `Host`
// over the same directory with a fresh `ItemsConnector`, so its counters and
// logs start empty. The directory outlives the first host: the temp directory
// is an `Arc` that `evict` hands on, so dropping the first host doesn't delete
// it.
mod codemode_recovery_after_forced_durable_object_eviction {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn replays_recorded_reads_without_executing_them_on_the_fresh_connector() {
        let h = host();
        let first = h
            .run(
                r#"async () => {
      const before = await items.list_items();
      const bytes = await items.get_bytes();
      const created = await items.create_item({ title: "x" });
      return {
        beforeCount: before.length,
        bytes: Array.from(bytes),
        created
      };
    }"#,
                RunOptions::default(),
            )
            .await;

        let (execution_id, _, _) = paused(first);
        let counts = h.execution_counts();
        assert_eq!((counts.list_items, counts.get_bytes), (1, 1));

        let h = h.evict();

        // The connector counters are instance-only. Both reset to zero, while the
        // pending action remains in the runtime facet's durable log.
        let counts = h.execution_counts();
        assert_eq!((counts.list_items, counts.get_bytes), (0, 0));
        let pending = h.pending(Some(&execution_id)).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].execution_id, execution_id);
        assert_eq!(pending[0].connector, "items");
        assert_eq!(pending[0].method, "create_item");

        let resumed = h.approve(&execution_id).await;
        let (_, result, _) = completed(resumed);

        assert_eq!(
            result,
            Some(json!({
                "beforeCount": 0,
                "bytes": [1, 2, 3, 4, 5],
                "created": { "id": 1, "title": "x" }
            }))
        );
        let counts = h.execution_counts();
        assert_eq!((counts.list_items, counts.get_bytes), (0, 0));
        assert_eq!(h.side_effects().created, vec![json!({ "title": "x" })]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disposes_the_fresh_connector_when_a_rehydrated_run_completes() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "dispose-me" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, _, _) = paused(first);
        assert_eq!(
            h.pass_ends(),
            vec![(execution_id.clone(), PassEndStatus::Paused)]
        );
        assert_eq!(h.lifecycle().disposed, vec![]);

        let h = h.evict();

        assert_eq!(h.pass_ends(), vec![]);
        let resumed = h.approve(&execution_id).await;
        completed(resumed);
        assert_eq!(
            h.lifecycle().disposed,
            vec![(execution_id.clone(), ExecutionEndStatus::Completed)]
        );
        assert_eq!(
            h.pass_ends(),
            vec![(execution_id.clone(), PassEndStatus::Completed)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_a_pending_run_reconstructed_from_storage() {
        let h = host();
        let first = h
            .run(
                r#"async () => await items.create_item({ title: "nope" })"#,
                RunOptions::default(),
            )
            .await;
        let (execution_id, pending, _) = paused(first);

        let h = h.evict();

        assert!(h.reject(pending[0].seq, &execution_id).await);
        assert_eq!(
            h.lifecycle().disposed,
            vec![(execution_id.clone(), ExecutionEndStatus::Rejected)]
        );
        let exec = h
            .executions(None)
            .await
            .into_iter()
            .find(|e| e.id == execution_id);
        assert_eq!(exec.map(|e| e.status), Some(ExecutionStatus::Rejected));
        assert_eq!(h.side_effects().created, Vec::<Value>::new());
        assert_eq!(h.pending(None).await, Vec::<PendingAction>::new());
    }
}
