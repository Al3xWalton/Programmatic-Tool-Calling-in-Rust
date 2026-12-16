//! Port of packages/codemode/src/executor-types.ts (codemode 0.5.9, 4d40001).
//!
//! Shared executor contract: implemented by anything that runs LLM-generated
//! code in a sandbox (the QuickJS executor here; `DynamicWorkerExecutor` and
//! `IframeSandboxExecutor` in Code Mode).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::Value;

// Rust port: async trait methods and stored async closures must be boxed to
// be object-safe, so this alias stands in for TypeScript's `Promise<T>`
// without pulling in an extra crate.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The outcome of one `Executor::execute` call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecuteResult {
    // Rust port: `None` is JavaScript `undefined`; `Some(Value::Null)` is `null`.
    pub result: Option<Value>,
    pub error: Option<String>,
    pub logs: Option<Vec<String>>,
}

// Rust port: the TypeScript tool function is `(...args: unknown[]) =>
// Promise<unknown>`. Here it takes the call's positional arguments (`...args`)
// and returns the result, or the error message (`err.message`, or
// `String(err)` for a non-Error). A Rust tool can't return `undefined`, so a
// tool with nothing to return returns `Value::Null`.
//
// Rust port: the call itself (the part before the returned future) runs
// synchronously on the sandbox thread, inside its current-thread runtime, so
// that calls start in JavaScript call order. Keep it quick and never block
// or spawn in it; async and I/O work belongs in the returned future, which
// runs on the caller's runtime.
pub type ToolFn =
    Arc<dyn Fn(Vec<Value>) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

// Rust port: convenience constructor (not in Code Mode) so a tool can be
// written as a plain async closure.
pub fn tool_fn<F, Fut>(f: F) -> ToolFn
where
    F: Fn(Vec<Value>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, String>> + Send + 'static,
{
    Arc::new(move |args| Box::pin(f(args)))
}

/// Internal resolved form of a tool provider, ready for execution.
/// The tool functions are keyed by tool name and exposed under `name.*`
/// inside the sandbox.
#[derive(Clone)]
pub struct ResolvedProvider {
    pub name: String,
    // Rust port: `IndexMap` keeps insertion order, like a JavaScript object.
    pub fns: IndexMap<String, ToolFn>,
    /// Optional sandbox-side JavaScript injected after the provider's namespace
    /// proxy is created. Use it to define real in-sandbox functions on the
    /// namespace (e.g. `codemode.step`) that wrap a local closure around host
    /// calls — something a plain dispatched fn cannot do, since closures can't
    /// cross the RPC boundary. Own properties assigned here take precedence over
    /// the dispatch proxy.
    pub prelude: Option<String>,
}

impl fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedProvider")
            .field("name", &self.name)
            .field("fns", &self.fns.keys().collect::<Vec<_>>())
            .field("prelude", &self.prelude)
            .finish()
    }
}

// Rust port: the TypeScript binding is any object with
// `callTool(method, args): Promise<unknown>`; here it is a trait. Workers RPC
// becomes a plain host call. `args` is `args[0]` from the sandbox, so it can
// be undefined: `None`.
//
// Rust port: `call_tool` itself (before its returned future) runs
// synchronously on the sandbox thread, inside its current-thread runtime, so
// that calls start in JavaScript call order. Keep it quick and never block
// or spawn in it; async and I/O work belongs in the returned future, which
// runs on the caller's runtime.
pub trait ConnectorTarget: Send + Sync {
    fn call_tool(
        &self,
        method: String,
        args: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, String>>;
}

/// A connector binding passable directly to the sandbox as an env binding.
/// The sandbox calls callTool(method, args) via Workers RPC —
/// no ToolDispatcher serialization layer needed.
#[derive(Clone)]
pub struct ConnectorBinding {
    pub name: String,
    /// The connector instance (WorkerEntrypoint subclass) or ServiceStub.
    pub binding: Arc<dyn ConnectorTarget>,
}

impl fmt::Debug for ConnectorBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectorBinding")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, Debug)]
pub struct ExecuteOptions {
    // Rust port: the TypeScript field is optional; an empty Vec stands for it.
    /// Connectors passed as env bindings — sandbox calls callTool via RPC.
    pub connectors: Vec<ConnectorBinding>,
}

/// An executor runs LLM-generated code in a sandbox, making the provided
/// tool functions callable under their namespace inside the sandbox.
///
/// Implementations should never throw — errors are returned in `ExecuteResult.error`.
pub trait Executor: Send + Sync {
    // Rust port: the TypeScript also accepts a deprecated
    // `Record<string, fn>` in place of the providers. Left out: a new crate
    // has no callers to stay compatible with.
    fn execute<'a>(
        &'a self,
        code: &'a str,
        providers: Vec<ResolvedProvider>,
        options: Option<ExecuteOptions>,
    ) -> BoxFuture<'a, ExecuteResult>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::task::{Context, Poll, Waker};

    // Rust port: extra tests (not in any Code Mode test file)

    /// Drives a future that is ready without waiting on anything.
    fn block_on<T>(mut fut: BoxFuture<'_, T>) -> T {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[test]
    fn tool_fn_builds_a_tool_that_returns_a_value() {
        let tool = tool_fn(|args| async move { Ok(json!({ "count": args.len() })) });
        let out = block_on(tool(vec![json!(1), json!("two")]));
        assert_eq!(out, Ok(json!({ "count": 2 })));
    }

    #[test]
    fn tool_fn_builds_a_tool_that_returns_an_error() {
        let tool = tool_fn(|_| async { Err("boom".to_string()) });
        assert_eq!(block_on(tool(vec![])), Err("boom".to_string()));
    }

    struct Echo;

    impl Executor for Echo {
        fn execute<'a>(
            &'a self,
            code: &'a str,
            providers: Vec<ResolvedProvider>,
            _options: Option<ExecuteOptions>,
        ) -> BoxFuture<'a, ExecuteResult> {
            Box::pin(async move {
                ExecuteResult {
                    result: Some(json!(code)),
                    logs: Some(providers.iter().map(|p| p.name.clone()).collect()),
                    ..Default::default()
                }
            })
        }
    }

    #[test]
    fn executor_works_through_dyn_references() {
        let provider = ResolvedProvider {
            name: "codemode".into(),
            fns: IndexMap::new(),
            prelude: None,
        };
        let by_ref: &dyn Executor = &Echo;
        let r = block_on(by_ref.execute("1 + 1", vec![provider.clone()], None));
        assert_eq!(r.result, Some(json!("1 + 1")));
        assert_eq!(r.error, None);
        assert_eq!(r.logs, Some(vec!["codemode".to_string()]));

        let shared: Arc<dyn Executor> = Arc::new(Echo);
        let r = block_on(shared.execute("x", vec![], Some(ExecuteOptions::default())));
        assert_eq!(r.result, Some(json!("x")));
    }

    struct Connector;

    impl ConnectorTarget for Connector {
        fn call_tool(
            &self,
            method: String,
            args: Option<Value>,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move { Ok(json!({ "method": method, "args": args })) })
        }
    }

    #[test]
    fn connector_target_works_through_arc_dyn() {
        let binding = ConnectorBinding {
            name: "conn".into(),
            binding: Arc::new(Connector),
        };
        let out = block_on(binding.binding.call_tool("ping".into(), None));
        assert_eq!(out, Ok(json!({ "method": "ping", "args": null })));
        let out = block_on(binding.binding.call_tool("ping".into(), Some(json!(1))));
        assert_eq!(out, Ok(json!({ "method": "ping", "args": 1 })));
        let options = ExecuteOptions {
            connectors: vec![binding],
        };
        assert_eq!(options.connectors.len(), 1);
    }

    #[test]
    fn resolved_provider_debug_lists_fn_names() {
        let mut fns = IndexMap::new();
        fns.insert("a".to_string(), tool_fn(|_| async { Ok(Value::Null) }));
        let p = ResolvedProvider {
            name: "p".into(),
            fns,
            prelude: None,
        };
        assert!(format!("{p:?}").contains("[\"a\"]"));
    }
}
