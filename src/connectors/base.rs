//! Port of packages/codemode/src/connectors/base.ts (codemode 0.5.9, 4d40001).
//!
//! Base for codemode connectors: the `CodemodeConnector` trait, and the
//! `ConnectorTool` each connector tool is described by.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use super::types::{
    ConnectorDescription, ExecutionEndStatus, PassEndStatus, Replay, ToolAnnotations,
    ToolExecuteContext,
};
use crate::executor_types::BoxFuture;
use crate::js::replace_first;
use crate::json_schema_types::{
    JsonSchemaToolDescriptor, JsonSchemaToolDescriptors, generate_types_from_json_schema,
};

// Rust port: the TypeScript `execute` is `(args: unknown, ctx?) =>
// Promise<unknown> | unknown`. Here it is a boxed async function: `args` is
// `Option<Value>` (`None` is `undefined`), the result is the value or the
// error message, and a tool with nothing to return gives `Value::Null` (as
// `ToolFn` does).
pub type ConnectorExecuteFn = Arc<
    dyn Fn(Option<Value>, Option<ToolExecuteContext>) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

// Rust port: the TypeScript `revert` is `(args, result, ctx?) => Promise<void>
// | void`; the same boxing as `ConnectorExecuteFn`, returning `()`.
pub type ConnectorRevertFn = Arc<
    dyn Fn(
            Option<Value>,
            Option<Value>,
            Option<ToolExecuteContext>,
        ) -> BoxFuture<'static, Result<(), String>>
        + Send
        + Sync,
>;

// Rust port: convenience constructor (not in Code Mode), in the style of
// `tool_fn`, so an `execute` can be written as a plain async closure.
pub fn connector_execute<F, Fut>(f: F) -> ConnectorExecuteFn
where
    F: Fn(Option<Value>, Option<ToolExecuteContext>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, String>> + Send + 'static,
{
    Arc::new(move |args, ctx| Box::pin(f(args, ctx)))
}

// Rust port: convenience constructor (not in Code Mode) for `revert`.
pub fn connector_revert<F, Fut>(f: F) -> ConnectorRevertFn
where
    F: Fn(Option<Value>, Option<Value>, Option<ToolExecuteContext>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    Arc::new(move |args, result, ctx| Box::pin(f(args, result, ctx)))
}

/// A single connector tool — everything about it in one place: docs, schema,
/// approval requirement, execution, and (optionally) how to undo it.
///
/// AI SDK tools are shape-compatible: a `ToolSet` can be returned from
/// `tools()` directly.
// Rust port: the functions are `Arc`s so a tool is `Clone`, as a JavaScript
// object is freely copied (`{ ...t, requiresApproval: true }`). `input_schema`
// and `output_schema` are JSON Schema as `Value`. `requires_approval` is a
// plain `bool`: the TypeScript only ever reads its truthiness.
#[derive(Clone)]
pub struct ConnectorTool {
    pub description: Option<String>,
    /// JSON Schema for the tool input. Defaults to an open object.
    pub input_schema: Option<Value>,
    pub output_schema: Option<Value>,
    /// Pause for user approval before executing. Omit to execute immediately.
    pub requires_approval: bool,
    /// Replay policy for the durable log. `"reexecute"` marks the call ephemeral:
    /// its result is never stored durably, and a replay re-executes the call
    /// instead of replaying a recorded result. Use it for idempotent reads whose
    /// results are large (file contents, directory listings) — they'd otherwise
    /// bloat the replay log. Incompatible with `requiresApproval` (an approved
    /// side effect must be logged, never re-executed). Defaults to `"log"`.
    pub replay: Option<Replay>,
    pub execute: ConnectorExecuteFn,
    /// Optional compensation for rollback: undo an applied call.
    pub revert: Option<ConnectorRevertFn>,
}

impl fmt::Debug for ConnectorTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectorTool")
            .field("description", &self.description)
            .field("input_schema", &self.input_schema)
            .field("output_schema", &self.output_schema)
            .field("requires_approval", &self.requires_approval)
            .field("replay", &self.replay)
            .field("execute", &"<fn>")
            .field("revert", &self.revert.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

// Rust port: a `Record` keeps insertion order, as an `IndexMap` does.
pub type ConnectorTools = IndexMap<String, ConnectorTool>;

// AI SDK v4 tools carry the schema as `parameters`; v5 as `inputSchema`
// (possibly a zod schema rather than JSON Schema). Use whichever looks like
// JSON Schema; fall back to an open object.
// Rust port: not ported: the `parameters` fallback (AI SDK v4 only). A
// `ConnectorTool` has no such field; only `input_schema` is checked.
fn tool_input_schema(t: &ConnectorTool) -> Value {
    if let Some(candidate) = &t.input_schema
        && let Some(object) = candidate.as_object()
        && (object.contains_key("type")
            || object.contains_key("properties")
            || object.contains_key("$ref"))
    {
        return candidate.clone();
    }
    json!({"type": "object"})
}

/// The per-instance cache behind `resolved_tools`.
// Rust port: TypeScript's `#toolsPromise` private field. A trait cannot hold
// fields, so each connector owns a `ConnectorState` and exposes it through
// `state()`. The `OnceCell` runs the first `tools()` call once, makes
// concurrent callers wait for it, and keeps an `Err`, as the cached promise
// keeps a rejection.
#[derive(Debug, Default)]
pub struct ConnectorState {
    tools: OnceCell<Result<Arc<ConnectorTools>, String>>,
}

/// Base class for codemode connectors.
///
/// A connector answers three questions: what global name does the model use
/// (`name`), what guidance does the model get (`instructions`), and what tools
/// exist (`tools` — each tool carries its own docs, schema, approval
/// requirement, execution, and optional revert).
///
/// The RPC surface (`describe`, `execute_tool`, `revert_action`,
/// `get_type_script_types`) is wire plumbing derived from the tools record — the
/// proxy tool calls it; connector authors don't implement it.
// Rust port: not ported: the `WorkerEntrypoint` base class, the constructor
// taking a `DurableObjectState | ExecutionContext` and `env`, and the `Env` and
// `Props` generics. They are Workers-only; a Rust connector is a plain struct.
// Rust port: the abstract class is a trait. Its methods are declared
// `protected` in TypeScript; a trait cannot hide them, so all are public. The
// async ones return a `BoxFuture` so the trait is usable as `dyn
// CodemodeConnector`, and `Err(String)` stands for a thrown `Error`'s message.
pub trait CodemodeConnector: Send + Sync {
    fn name(&self) -> String;

    fn instructions(&self) -> Option<String> {
        None
    }

    /// The single authoring surface: one record, one entry per tool.
    /// Derived connectors (MCP, OpenAPI) generate this for you.
    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>>;

    /// Decoration hook, called once per tool. Override to adjust tools you
    /// didn't author inline — e.g. mark a derived MCP tool as requiring
    /// approval, or attach a revert:
    ///
    /// ```ignore
    /// fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
    ///     if name == "create_issue" {
    ///         return ConnectorTool { requires_approval: true, ..t };
    ///     }
    ///     t
    /// }
    /// ```
    fn tool(&self, _name: &str, t: ConnectorTool) -> ConnectorTool {
        t
    }

    /// The cache that `resolved_tools` fills; see `ConnectorState`.
    fn state(&self) -> &ConnectorState;

    // Rust port: the TypeScript `!t || typeof t !== "object"` filter is not
    // ported: a `ConnectorTool` cannot be anything else.
    fn resolved_tools(&self) -> BoxFuture<'_, Result<Arc<ConnectorTools>, String>> {
        Box::pin(async move {
            self.state()
                .tools
                .get_or_init(|| async {
                    let tools = self.tools().await?;
                    let mut out = ConnectorTools::new();
                    for (name, t) in tools {
                        let decorated = self.tool(&name, t);
                        out.insert(name, decorated);
                    }
                    Ok(Arc::new(out))
                })
                .await
                .clone()
        })
    }

    // -------------------------------------------------------------------------
    // RPC surface — derived from the tools record, called by the proxy tool.
    // -------------------------------------------------------------------------

    // Rust port: a Rust override cannot call the default body (TypeScript's
    // `super.describe()`), so the body is `describe_base`, which an override
    // can call instead.
    fn describe(&self) -> BoxFuture<'_, Result<ConnectorDescription, String>> {
        describe_base(self)
    }

    fn execute_tool(
        &self,
        method: &str,
        args: Option<Value>,
        ctx: Option<ToolExecuteContext>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let method = method.to_string();
        Box::pin(async move {
            let tools = self.resolved_tools().await?;
            // Rust port: TypeScript looks the name up on a plain object, so
            // `"constructor"` finds `Object.prototype.constructor` and fails
            // with a TypeError; here an unknown name is always "not found".
            let Some(tool) = tools.get(&method) else {
                return Err(format!("Tool \"{method}\" not found on {}", self.name()));
            };
            // Rust port: the TypeScript's `return await` note (a workerd
            // unhandled-rejection quirk) does not apply.
            (tool.execute)(args, ctx).await
        })
    }

    /// Revert an applied action. Returns whether a revert actually ran — reads and
    /// tools without a `revert` are a no-op and return `false`, so the runtime can
    /// mark only the entries it truly reverted.
    fn revert_action(
        &self,
        method: &str,
        args: Option<Value>,
        result: Option<Value>,
        ctx: Option<ToolExecuteContext>,
    ) -> BoxFuture<'_, Result<bool, String>> {
        let method = method.to_string();
        Box::pin(async move {
            let tools = self.resolved_tools().await?;
            let Some(revert) = tools.get(&method).and_then(|tool| tool.revert.as_ref()) else {
                return Ok(false);
            };
            revert(args, result, ctx).await?;
            Ok(true)
        })
    }

    /// Called at the end of every execution *pass* — including a pass that ends
    /// in a pause awaiting approval, where `dispose_execution` deliberately does
    /// NOT fire. Override to release per-pass resources: an open socket, a lease,
    /// an in-memory cache entry. Per-execution resources (e.g. a browser session
    /// that must survive the pause for the resume) belong in `dispose_execution`.
    ///
    /// On a terminal pass, `on_pass_end` fires first, then `dispose_execution`.
    ///
    /// Contract for implementers: be idempotent, don't rely on instance memory
    /// (a resume may run on a fresh instance), and don't throw — the runtime
    /// ignores rejections from this hook.
    fn on_pass_end(&self, _execution_id: &str, _status: PassEndStatus) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Called once when a codemode execution reaches a terminal state — completed,
    /// errored, rejected, or rolled back — and will not resume. Override to tear
    /// down any per-execution resource this connector opened for that run, keyed
    /// by `execution_id` (e.g. close a browser/CDP session).
    ///
    /// It is deliberately *not* called when a run pauses for approval: a paused
    /// run may resume later, possibly in a fresh Worker invocation, so a resource
    /// scoped to the whole run must outlive a pause. This hook is the single point
    /// where teardown is safe.
    ///
    /// Contract for implementers:
    /// - Be idempotent. It may fire more than once for the same execution (a
    ///   completed run that is later rolled back) and a no-op is expected the
    ///   second time.
    /// - Don't rely on instance memory. It may run on a different connector
    ///   instance than the one that opened the resource (the host can reconstruct
    ///   connectors per request, and the opening pass may have hibernated), so
    ///   read what you need from durable storage keyed by `execution_id`.
    /// - Don't throw. Teardown failures must not turn a finished run into a
    ///   failure; the runtime ignores rejections from this hook.
    ///
    /// The default is a no-op, so connectors that own no per-execution state
    /// don't implement it.
    fn dispose_execution(
        &self,
        _execution_id: &str,
        _status: ExecutionEndStatus,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    // Rust port: calls `self.describe()` through dispatch, as `this.describe()`
    // does, so an override of `describe` is honoured.
    fn get_type_script_types(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async move {
            let ConnectorDescription { descriptors, .. } = self.describe().await?;
            Ok(replace_first(
                &generate_types_from_json_schema(&descriptors),
                "declare const codemode",
                &format!("declare const {}", self.name()),
            ))
        })
    }
}

/// The default body of `CodemodeConnector::describe`: the description derived
/// from the tools record. A `describe` override calls this where TypeScript
/// calls `super.describe()`.
pub fn describe_base<C: CodemodeConnector + ?Sized>(
    connector: &C,
) -> BoxFuture<'_, Result<ConnectorDescription, String>> {
    Box::pin(async move {
        let tools = connector.resolved_tools().await?;
        let mut descriptors = JsonSchemaToolDescriptors::new();
        let mut annotations: IndexMap<String, ToolAnnotations> = IndexMap::new();
        for (name, t) in tools.iter() {
            if t.requires_approval && t.replay == Some(Replay::Reexecute) {
                // An approved action is a side effect; replaying it by re-executing
                // would re-apply the side effect on every later resume of the run.
                return Err(format!(
                    "Connector \"{}\" tool \"{name}\" cannot combine \
                     requiresApproval with replay: \"reexecute\" — approved actions \
                     must be logged, not re-executed.",
                    connector.name()
                ));
            }
            descriptors.insert(
                name.clone(),
                JsonSchemaToolDescriptor {
                    description: t.description.clone(),
                    input_schema: tool_input_schema(t),
                    output_schema: t.output_schema.clone(),
                },
            );
            if t.requires_approval || t.replay == Some(Replay::Reexecute) {
                annotations.insert(
                    name.clone(),
                    ToolAnnotations {
                        requires_approval: t.requires_approval.then_some(true),
                        replay: (t.replay == Some(Replay::Reexecute)).then_some(Replay::Reexecute),
                    },
                );
            }
        }
        Ok(ConnectorDescription {
            name: connector.name(),
            instructions: connector.instructions(),
            descriptors,
            annotations: Some(annotations),
        })
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    type Log = Arc<Mutex<Vec<Value>>>;

    fn push(log: &Log, value: Value) {
        if let Ok(mut guard) = log.lock() {
            guard.push(value);
        }
    }

    fn snapshot(log: &Log) -> Vec<Value> {
        log.lock().map(|guard| guard.clone()).unwrap_or_default()
    }

    // The `tools()` of `ItemsConnector`, shared by the test connectors.
    fn items_tools(created: &Log, deleted: &Log) -> ConnectorTools {
        let created = created.clone();
        let deleted = deleted.clone();
        let mut tools = ConnectorTools::new();
        tools.insert(
            "listItems".into(),
            ConnectorTool {
                description: Some("List all items.".into()),
                input_schema: Some(json!({"type": "object"})),
                output_schema: None,
                requires_approval: false,
                replay: None,
                execute: connector_execute(|_args, _ctx| async { Ok(json!(["a", "b"])) }),
                revert: None,
            },
        );
        tools.insert(
            "createItem".into(),
            ConnectorTool {
                description: Some("Create an item.".into()),
                input_schema: None,
                output_schema: None,
                requires_approval: true,
                replay: None,
                execute: connector_execute(move |args, _ctx| {
                    let created = created.clone();
                    async move {
                        push(&created, args.unwrap_or(Value::Null));
                        Ok(json!({"id": 1}))
                    }
                }),
                revert: Some(connector_revert(move |_args, result, _ctx| {
                    let deleted = deleted.clone();
                    async move {
                        push(&deleted, result.unwrap_or(Value::Null));
                        Ok(())
                    }
                })),
            },
        );
        tools
    }

    #[derive(Default)]
    struct ItemsConnector {
        state: ConnectorState,
        created: Log,
        deleted: Log,
        tools_calls: Arc<AtomicUsize>,
    }

    impl CodemodeConnector for ItemsConnector {
        fn name(&self) -> String {
            "items".into()
        }

        fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
            self.tools_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(items_tools(&self.created, &self.deleted)) })
        }

        fn state(&self) -> &ConnectorState {
            &self.state
        }
    }

    // class Decorated extends ItemsConnector: `listItems` requires approval.
    #[derive(Default)]
    struct Decorated(ItemsConnector);

    impl CodemodeConnector for Decorated {
        fn name(&self) -> String {
            self.0.name()
        }
        fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
            self.0.tools()
        }
        fn state(&self) -> &ConnectorState {
            self.0.state()
        }
        fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
            if name == "listItems" {
                ConnectorTool {
                    requires_approval: true,
                    ..t
                }
            } else {
                t
            }
        }
    }

    // class Ephemeral extends ItemsConnector: `listItems` replays by re-executing.
    #[derive(Default)]
    struct Ephemeral(ItemsConnector);

    impl CodemodeConnector for Ephemeral {
        fn name(&self) -> String {
            self.0.name()
        }
        fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
            self.0.tools()
        }
        fn state(&self) -> &ConnectorState {
            self.0.state()
        }
        fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
            if name == "listItems" {
                ConnectorTool {
                    replay: Some(Replay::Reexecute),
                    ..t
                }
            } else {
                t
            }
        }
    }

    // class Broken extends ItemsConnector: `createItem` combines both.
    #[derive(Default)]
    struct Broken(ItemsConnector);

    impl CodemodeConnector for Broken {
        fn name(&self) -> String {
            self.0.name()
        }
        fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
            self.0.tools()
        }
        fn state(&self) -> &ConnectorState {
            self.0.state()
        }
        fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
            if name == "createItem" {
                ConnectorTool {
                    replay: Some(Replay::Reexecute),
                    ..t
                }
            } else {
                t
            }
        }
    }

    fn annotation(requires_approval: Option<bool>, replay: Option<Replay>) -> ToolAnnotations {
        ToolAnnotations {
            requires_approval,
            replay,
        }
    }

    mod codemode_connector_base {
        use super::*;

        #[tokio::test]
        async fn derives_describe_from_the_tools_record() {
            let connector = ItemsConnector::default();
            let desc = connector.describe().await.unwrap();

            assert_eq!(desc.name, "items");
            assert_eq!(
                desc.descriptors.keys().collect::<Vec<_>>(),
                vec!["listItems", "createItem"]
            );
            assert_eq!(
                desc.descriptors["listItems"].description.as_deref(),
                Some("List all items.")
            );
            // requiresApproval surfaces as an annotation; reads have none
            let mut expected = IndexMap::new();
            expected.insert("createItem".to_string(), annotation(Some(true), None));
            assert_eq!(desc.annotations, Some(expected));
        }

        #[tokio::test]
        async fn dispatches_execute_tool_and_revert_action_to_the_tool_entry() {
            let connector = ItemsConnector::default();

            assert_eq!(
                connector
                    .execute_tool("listItems", Some(json!({})), None)
                    .await,
                Ok(json!(["a", "b"]))
            );
            assert_eq!(
                connector
                    .execute_tool("createItem", Some(json!({"title": "x"})), None)
                    .await,
                Ok(json!({"id": 1}))
            );
            assert_eq!(snapshot(&connector.created), vec![json!({"title": "x"})]);

            assert_eq!(
                connector
                    .revert_action(
                        "createItem",
                        Some(json!({"title": "x"})),
                        Some(json!({"id": 1})),
                        None
                    )
                    .await,
                Ok(true)
            );
            assert_eq!(snapshot(&connector.deleted), vec![json!({"id": 1})]);
            // tools without revert are a no-op and report that nothing was reverted
            assert_eq!(
                connector
                    .revert_action("listItems", Some(json!({})), Some(Value::Null), None)
                    .await,
                Ok(false)
            );

            assert_eq!(
                connector.execute_tool("nope", Some(json!({})), None).await,
                Err("Tool \"nope\" not found on items".to_string())
            );
        }

        #[tokio::test]
        async fn applies_the_tool_name_t_decoration_hook() {
            let desc = Decorated::default().describe().await.unwrap();
            assert_eq!(
                desc.annotations.unwrap().get("listItems"),
                Some(&annotation(Some(true), None))
            );
        }

        #[tokio::test]
        async fn surfaces_replay_reexecute_as_an_ephemeral_annotation() {
            let desc = Ephemeral::default().describe().await.unwrap();
            let mut expected = IndexMap::new();
            expected.insert(
                "listItems".to_string(),
                annotation(None, Some(Replay::Reexecute)),
            );
            expected.insert("createItem".to_string(), annotation(Some(true), None));
            assert_eq!(desc.annotations, Some(expected));
        }

        #[tokio::test]
        async fn rejects_a_tool_that_combines_requires_approval_with_replay_reexecute() {
            let err = Broken::default().describe().await.unwrap_err();
            assert!(
                err.contains("cannot combine requiresApproval with replay"),
                "{err}"
            );
        }
    }

    // Rust port: extra tests (not in connectors.test.ts)

    #[tokio::test]
    async fn combine_error_message_is_word_for_word() {
        assert_eq!(
            Broken::default().describe().await,
            Err(
                "Connector \"items\" tool \"createItem\" cannot combine requiresApproval \
                 with replay: \"reexecute\" — approved actions must be logged, not re-executed."
                    .to_string()
            )
        );
    }

    #[tokio::test]
    async fn describe_always_returns_annotations_even_when_empty() {
        struct Bare(ConnectorState);
        impl CodemodeConnector for Bare {
            fn name(&self) -> String {
                "bare".into()
            }
            fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
                Box::pin(async { Ok(ConnectorTools::new()) })
            }
            fn state(&self) -> &ConnectorState {
                &self.0
            }
        }
        let desc = Bare(ConnectorState::default()).describe().await.unwrap();
        assert_eq!(desc.annotations, Some(IndexMap::new()));
        assert_eq!(desc.instructions, None);
    }

    #[tokio::test]
    async fn tools_runs_once_across_several_calls() {
        let connector = ItemsConnector::default();
        connector.describe().await.unwrap();
        connector.describe().await.unwrap();
        connector
            .execute_tool("listItems", None, None)
            .await
            .unwrap();
        assert_eq!(connector.tools_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tools_runs_once_across_concurrent_calls() {
        struct Slow {
            state: ConnectorState,
            calls: AtomicUsize,
        }
        impl CodemodeConnector for Slow {
            fn name(&self) -> String {
                "slow".into()
            }
            fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    tokio::task::yield_now().await;
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Ok(ConnectorTools::new())
                })
            }
            fn state(&self) -> &ConnectorState {
                &self.state
            }
        }
        let slow = Slow {
            state: ConnectorState::default(),
            calls: AtomicUsize::new(0),
        };
        let (a, b, c) = tokio::join!(slow.describe(), slow.describe(), slow.resolved_tools());
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        assert_eq!(slow.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_err_from_tools_is_cached_and_returned_again() {
        struct Failing {
            state: ConnectorState,
            calls: AtomicUsize,
        }
        impl CodemodeConnector for Failing {
            fn name(&self) -> String {
                "failing".into()
            }
            fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move { Err(format!("boom {n}")) })
            }
            fn state(&self) -> &ConnectorState {
                &self.state
            }
        }
        let failing = Failing {
            state: ConnectorState::default(),
            calls: AtomicUsize::new(0),
        };
        assert_eq!(failing.describe().await, Err("boom 0".to_string()));
        assert_eq!(
            failing.execute_tool("x", None, None).await,
            Err("boom 0".to_string())
        );
        assert_eq!(failing.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_tool_on_an_unknown_method_gives_the_exact_message() {
        let connector = ItemsConnector::default();
        assert_eq!(
            connector.execute_tool("constructor", None, None).await,
            Err("Tool \"constructor\" not found on items".to_string())
        );
    }

    #[tokio::test]
    async fn revert_action_returns_false_when_the_tool_has_no_revert() {
        let connector = ItemsConnector::default();
        assert_eq!(
            connector.revert_action("listItems", None, None, None).await,
            Ok(false)
        );
        assert_eq!(
            connector.revert_action("missing", None, None, None).await,
            Ok(false)
        );
    }

    #[tokio::test]
    async fn tool_input_schema_falls_back_to_an_open_object() {
        let desc = ItemsConnector::default().describe().await.unwrap();
        // `createItem` has no input schema.
        assert_eq!(
            desc.descriptors["createItem"].input_schema,
            json!({"type": "object"})
        );
        assert_eq!(
            desc.descriptors["listItems"].input_schema,
            json!({"type": "object"})
        );
        let mut t = items_tools(&Log::default(), &Log::default())["listItems"].clone();
        t.input_schema = Some(json!({"description": "no type, properties or $ref"}));
        assert_eq!(tool_input_schema(&t), json!({"type": "object"}));
        t.input_schema = Some(json!({"$ref": "#/x"}));
        assert_eq!(tool_input_schema(&t), json!({"$ref": "#/x"}));
    }

    #[tokio::test]
    async fn get_type_script_types_renames_the_declaration() {
        let types = ItemsConnector::default()
            .get_type_script_types()
            .await
            .unwrap();
        assert!(types.contains("declare const items"), "{types}");
        assert!(!types.contains("declare const codemode"), "{types}");
    }

    #[tokio::test]
    async fn get_type_script_types_with_a_dollar_in_the_connector_name() {
        struct Dollar(ConnectorState);
        impl CodemodeConnector for Dollar {
            fn name(&self) -> String {
                "a$&b".into()
            }
            fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
                Box::pin(async { Ok(ConnectorTools::new()) })
            }
            fn state(&self) -> &ConnectorState {
                &self.0
            }
        }
        // `a$&b` as a JavaScript replacement string would insert the match.
        let types = Dollar(ConnectorState::default())
            .get_type_script_types()
            .await
            .unwrap();
        let expected = replace_first(
            &generate_types_from_json_schema(&JsonSchemaToolDescriptors::new()),
            "declare const codemode",
            "declare const a$&b",
        );
        assert_eq!(types, expected);
        assert!(
            types.contains("declare const adeclare const codemodeb"),
            "{types}"
        );
    }

    #[tokio::test]
    async fn get_type_script_types_honours_a_describe_override() {
        struct Overriding(ItemsConnector);
        impl CodemodeConnector for Overriding {
            fn name(&self) -> String {
                self.0.name()
            }
            fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
                self.0.tools()
            }
            fn state(&self) -> &ConnectorState {
                self.0.state()
            }
            fn describe(&self) -> BoxFuture<'_, Result<ConnectorDescription, String>> {
                Box::pin(async move {
                    let mut desc = describe_base(self).await?;
                    desc.descriptors.shift_remove("createItem");
                    Ok(desc)
                })
            }
        }
        let connector = Overriding(ItemsConnector::default());
        let types = connector.get_type_script_types().await.unwrap();
        assert!(types.contains("listItems"), "{types}");
        assert!(!types.contains("createItem"), "{types}");
        // The default `describe` of the wrapped connector still has both.
        let plain = ItemsConnector::default()
            .get_type_script_types()
            .await
            .unwrap();
        assert!(plain.contains("createItem"), "{plain}");
    }

    #[tokio::test]
    async fn works_through_a_dyn_connector() {
        let connector: Arc<dyn CodemodeConnector> = Arc::new(ItemsConnector::default());
        let desc = connector.describe().await.unwrap();
        assert_eq!(desc.name, "items");
        assert_eq!(desc.descriptors.len(), 2);
        connector.on_pass_end("e1", PassEndStatus::Paused).await;
        connector
            .dispose_execution("e1", ExecutionEndStatus::Completed)
            .await;
    }
}
