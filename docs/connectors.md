# Connectors

_Adapted from Code Mode's docs/codemode/connectors.md (@cloudflare/codemode 0.5.9, MIT). Where ptc differs, this page says so._

Connectors are trait-based integrations that bridge external services into the codemode sandbox.

**Why this exists:** there should be one way to add a capability. Whether the source is an MCP server, an OpenAPI spec, a set of tools, or your own service, the answer is the same: wrap it in a connector, put it in a runtime, and the model sees it as a typed global (`github.list_pull_requests(...)`). The model-facing protocol never changes. Only the trait you implement does.

Connectors define and execute tools. The [Runtime](runtime.md) routes every call through a durable log. The connector owns definition and execution, while the runtime owns state, approvals, and rollback.

A connector answers three questions: what global name does the model use (`name`), what guidance does the model get (`instructions`), and what tools exist (`tools`). Each tool carries its own docs, schema, approval requirement, execution, and optional revert. **Everything about a tool lives in one place.**

If you only want to use MCP servers, you don't write any of this. `ptc serve` makes a connector for each `[servers.<name>]` entry in its config. See [In `ptc serve`](#in-ptc-serve).

## Base class

In Rust the base class is the `CodemodeConnector` trait:

```rust
use ptc::connectors::base::{ConnectorState, connector_execute, connector_revert};
use ptc::executor_types::BoxFuture;
use ptc::{CodemodeConnector, ConnectorTool, ConnectorTools};
use serde_json::json;

pub struct MyConnector {
    state: ConnectorState,
}

impl CodemodeConnector for MyConnector {
    fn name(&self) -> String {
        "myService".into()
    }

    fn instructions(&self) -> Option<String> {
        Some("Use for interacting with My Service.".into())
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        Box::pin(async move {
            let mut tools = ConnectorTools::new();
            tools.insert(
                "listItems".into(),
                ConnectorTool {
                    description: Some("List all items.".into()),
                    input_schema: Some(json!({
                        "type": "object",
                        "properties": { "limit": { "type": "number" } }
                    })),
                    output_schema: None,
                    requires_approval: false,
                    replay: None,
                    execute: connector_execute(|_args, _ctx| async move {
                        Ok(json!([{ "id": 1, "title": "First" }]))
                    }),
                    revert: None,
                },
            );
            tools.insert(
                "createItem".into(),
                ConnectorTool {
                    description: Some("Create an item.".into()),
                    input_schema: Some(json!({
                        "type": "object",
                        "properties": { "title": { "type": "string" } },
                        "required": ["title"]
                    })),
                    output_schema: None,
                    requires_approval: true,
                    replay: None,
                    execute: connector_execute(|_args, _ctx| async move { Ok(json!({ "id": 2 })) }),
                    revert: Some(connector_revert(|_args, result, _ctx| async move {
                        let id = result.as_ref().and_then(|r| r["id"].as_i64());
                        println!("deleting item {id:?}");
                        Ok(())
                    })),
                },
            );
            Ok(tools)
        })
    }
}
```

`ConnectorTools` is an `IndexMap<String, ConnectorTool>`, so tools keep the order you insert them. A tool's `execute` is an async closure, and `connector_execute` and `connector_revert` box one for you. An `Err(String)` is a thrown error: the sandbox sees it as an exception with that message.

### Authoring surface

| Method | Required | Purpose |
| --- | --- | --- |
| `name()` | Yes | Unique namespace in the sandbox (`github`, `stripe`, etc.). It must be a JavaScript identifier |
| `instructions()` | No | Guidance shown to the model |
| `tools()` | Yes | One record, one entry per tool (derived connectors generate it for you) |
| `tool(name, t)` | No | Decoration hook: adjust tools you didn't author inline (approval, revert, docs) |
| `state()` | Yes | Returns the `ConnectorState` the trait uses to cache `tools()`. Hold one in your struct and return it, as above |

### Each tool

```rust
// From ptc::connectors::base (excerpt).
pub type ConnectorExecuteFn = Arc<
    dyn Fn(Option<Value>, Option<ToolExecuteContext>) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

pub type ConnectorRevertFn = Arc<
    dyn Fn(
            Option<Value>,
            Option<Value>,
            Option<ToolExecuteContext>,
        ) -> BoxFuture<'static, Result<(), String>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct ConnectorTool {
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub output_schema: Option<Value>,
    pub requires_approval: bool,
    pub replay: Option<Replay>,
    pub execute: ConnectorExecuteFn,
    pub revert: Option<ConnectorRevertFn>,
}

// From ptc::connectors (excerpt).
pub struct ToolExecuteContext {
    pub execution_id: String,
}
```

- `input_schema` is JSON Schema. It defaults to an open object.
- `args` is `None` when the script passed nothing, as `undefined` is in JavaScript.
- `execute` and `revert` receive an optional context carrying the `execution_id` of the run they belong to. The id is stable across a run's pause and resume passes, so it's the key to use for any resource scoped to the whole execution (see [Per-execution resources](#per-execution-resources)).
- Values are `serde_json::Value`. A result crosses the sandbox boundary as JSON, so a `Uint8Array` or `ArrayBuffer` arrives as a codec envelope, where Code Mode's host would get the real value. A `BigInt` can't be passed as an argument; it becomes an envelope only in the script's final result.

`requires_approval: true` pauses the run for [approval](approvals.md). `revert` enables [rollback](runtime.md#rollback). Everything else executes immediately and is recorded in the durable log.

ptc has no AI SDK. The nearest thing is `ToolSetConnector`, which turns a set of tool descriptors (a JSON Schema and a Rust closure each) into one connector. A descriptor's `needs_approval` becomes `requires_approval`:

```rust
use ptc::executor_types::tool_fn;
use ptc::tool_types::ToolDescriptor;
use ptc::{ToolDescriptors, ToolSetConnector, ToolSetConnectorOptions, tool_set_connector};
use serde_json::json;

pub fn linear_connector() -> ToolSetConnector {
    let mut tools = ToolDescriptors::new();
    tools.insert(
        "list_issues".into(),
        ToolDescriptor {
            description: Some("List issues.".into()),
            input_schema: json!({ "type": "object", "properties": { "team": { "type": "string" } } }),
            output_schema: None,
            execute: Some(tool_fn(|_args| async move { Ok(json!([])) })),
            needs_approval: false,
        },
    );
    tool_set_connector(ToolSetConnectorOptions {
        name: Some("linear".into()),
        instructions: None,
        tools,
    })
}
```

The name defaults to `tools`. A descriptor with no `execute` is left out, with a warning on stderr, because the sandbox couldn't call it. A tool set's tools don't receive the execution id, so use your own connector for per-execution resources.

### RPC surface (derived, you don't implement this)

The runtime talks to connectors through methods that the trait derives from the tools record. In Code Mode these cross Workers RPC. In ptc they are plain method calls on the connector:

- `describe()`: name, instructions, descriptors, annotations
- `get_type_script_types()`: TypeScript declarations for describe
- `execute_tool(method, args, ctx)`: dispatch to the tool's `execute`
- `revert_action(method, args, result, ctx)`: dispatch to the tool's `revert`

## Per-execution resources

Some connectors own a resource that must live for the lifetime of one run: a browser or CDP session, a database transaction, a temp workspace. Two pieces of the contract make this work:

1. **`execute(args, ctx)`** receives the `execution_id`. Use it to lazily acquire (or reconnect to) the resource on first use, keyed by that id. Because the id is stable across pause and resume, the resource is addressable even after a run pauses for approval and resumes later. ptc keeps a paused run in its SQLite file, so it can resume in a later process, after a restart. `ctx` is an `Option`, so read it as `ctx.map(|c| c.execution_id)`. The runtime always provides it on a real call.
2. **`dispose_execution(execution_id, status)`** is called when the run reaches a **terminal** state, so you can tear the resource down.

```rust
use ptc::connectors::base::{ConnectorState, connector_execute};
use ptc::connectors::{ExecutionEndStatus, PassEndStatus};
use ptc::executor_types::BoxFuture;
use ptc::{CodemodeConnector, ConnectorTool, ConnectorTools};
use serde_json::json;

pub struct BrowserConnector {
    state: ConnectorState,
}

impl BrowserConnector {
    // A session is a directory keyed by the execution id, so any instance can find it.
    fn session_dir(execution_id: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("browser-session-{execution_id}"))
    }

    async fn close_session_for(&self, execution_id: &str) {
        // Already gone is fine: this runs more than once.
        let _ = std::fs::remove_dir_all(Self::session_dir(execution_id));
    }

    async fn close_socket_for(&self, _execution_id: &str) {}
}

impl CodemodeConnector for BrowserConnector {
    fn name(&self) -> String {
        "browser".into()
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        Box::pin(async move {
            let mut tools = ConnectorTools::new();
            tools.insert(
                "navigate".into(),
                ConnectorTool {
                    description: Some("Open a URL in the run's browser session.".into()),
                    input_schema: None,
                    output_schema: None,
                    requires_approval: false,
                    replay: None,
                    execute: connector_execute(|args, ctx| async move {
                        let id = ctx.map(|c| c.execution_id).ok_or("no execution id")?;
                        let dir = BrowserConnector::session_dir(&id);
                        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                        let url = args.and_then(|a| a["url"].as_str().map(String::from));
                        Ok(json!({ "session": id, "url": url }))
                    }),
                    revert: None,
                },
            );
            Ok(tools)
        })
    }

    // Fires on completed / error / rejected / rolled_back, never on pause.
    fn dispose_execution(
        &self,
        execution_id: &str,
        _status: ExecutionEndStatus,
    ) -> BoxFuture<'_, ()> {
        let execution_id = execution_id.to_string();
        Box::pin(async move { self.close_session_for(&execution_id).await })
    }

    // Keep the session (per execution) across a pause, but close the socket
    // (per pass). The resume pass reconnects.
    fn on_pass_end(&self, execution_id: &str, _status: PassEndStatus) -> BoxFuture<'_, ()> {
        let execution_id = execution_id.to_string();
        Box::pin(async move { self.close_socket_for(&execution_id).await })
    }
}
```

`dispose_execution` is deliberately **not** called when a run pauses for approval. A paused run may resume, so a resource scoped to the whole run must survive the pause. It fires for **every** connector in the runtime on each terminal transition, not just the ones a run used, so a connector that opened nothing should find nothing to close. `status` is one of:

| `ExecutionEndStatus` | When |
| --- | --- |
| `Completed` | the run finished and returned a result |
| `Error` | the run threw or hit a replay divergence |
| `Rejected` | a pending action was rejected by the user |
| `RolledBack` | the run's applied effects were reverted |

The default is a no-op, so connectors with no per-run state skip it. The rules for implementing it:

- **Idempotent.** It fires on each terminal transition, so it can run more than once for one execution. A `Completed` run that is later rolled back disposes twice. The second call should do nothing.
- **No instance memory.** It may run on a different connector instance than the one that opened the resource. A run can resume after a restart, so read what you need from durable storage keyed by `execution_id`.
- **Never fails.** Teardown failures must not turn a finished run into a failure. The hook returns `()`, and the runtime ignores anything that goes wrong inside it.

> To abandon a paused run and release its resources, [`reject`](approvals.md) the pending action. That is a terminal transition and fires `dispose_execution`. Stale paused runs nobody answers can be reclaimed in bulk with [`expire_paused`](runtime.md#retention); `ptc serve --durable` does this once at startup. (`rollback` only fires `dispose_execution` when it actually reverts an effect. A paused, read-only run isn't terminated by rollback.)

### Per-pass resources

`on_pass_end(execution_id, status)` fires at the end of **every** execution pass, including a pass that ends in a pause, where `dispose_execution` deliberately does not fire. Use it to release per-pass resources: an open socket, a lease, an in-memory cache entry. `status` is a `PassEndStatus`: the four terminal statuses above, or `Paused`. On a terminal pass, `on_pass_end` fires first, then `dispose_execution`. The example above shows both hooks.

The same implementation rules as `dispose_execution` apply: idempotent, no instance memory, never fails.

## Replay policy

By default every call's result is recorded in the durable log and replayed on resume. A tool whose results are large and cheap to recompute can opt out with `replay: Some(Replay::Reexecute)`:

```rust
use ptc::connectors::Replay;
use ptc::connectors::base::connector_execute;
use ptc::{ConnectorTool, ConnectorTools};

pub fn read_file_tools() -> ConnectorTools {
    let mut tools = ConnectorTools::new();
    tools.insert(
        "read_file".into(),
        ConnectorTool {
            description: Some("Read a file from the workspace.".into()),
            input_schema: None,
            output_schema: None,
            requires_approval: false,
            // Ephemeral: re-runs on replay, and the result is never stored.
            replay: Some(Replay::Reexecute),
            execute: connector_execute(|args, _ctx| async move {
                let path = args
                    .as_ref()
                    .and_then(|a| a["path"].as_str())
                    .ok_or("path is required")?
                    .to_string();
                std::fs::read_to_string(&path)
                    .map(serde_json::Value::String)
                    .map_err(|e| e.to_string())
            }),
            revert: None,
        },
    );
    tools
}
```

The call is still logged (for sequencing and divergence detection), but its result stays out of the durable log and a replay **re-executes** it. Only use this for idempotent reads. The call runs again on every resume pass, and the value may legitimately differ across passes, which the code must tolerate. `Replay::Reexecute` cannot be combined with `requires_approval`: an approved side effect must be logged, never re-executed. A connector that does so fails in `describe()` with an error naming the tool.

## McpConnector

Wraps an MCP server. Each MCP tool becomes one entry in the tools record, executing through the connection's `call_tool`. Tool names are sanitized into valid JavaScript identifiers (`list-issues` becomes `list_issues`).

Implement `create_connection()` on a type, and decorate derived tools with the `tool(name, t)` hook. Wrap the type in an `McpConnectorHost` to get a `CodemodeConnector`:

```rust
use std::sync::Arc;

use ptc::connectors::base::connector_revert;
use ptc::connectors::{McpConnectionLike, McpConnector, McpConnectorHost};
use ptc::executor_types::BoxFuture;
use ptc::ConnectorTool;

pub struct GithubConnector {
    conn: Arc<dyn McpConnectionLike>,
}

impl McpConnector for GithubConnector {
    fn name(&self) -> String {
        "github".into()
    }

    fn instructions(&self) -> Option<String> {
        Some("Use for GitHub operations.".into())
    }

    fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
        Box::pin(async move { Ok(self.conn.clone()) })
    }

    fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
        if name == "create_issue" {
            return ConnectorTool {
                requires_approval: true,
                revert: Some(connector_revert(|_args, result, _ctx| async move {
                    println!("closing {result:?}");
                    Ok(())
                })),
                ..t
            };
        }
        t
    }
}

pub fn github(conn: Arc<dyn McpConnectionLike>) -> McpConnectorHost<GithubConnector> {
    McpConnectorHost::new(GithubConnector { conn })
}
```

| Method | Purpose |
| --- | --- |
| `create_connection()` | Required. Return an MCP connection. |
| `tool_name(tool)` | Override to customize how MCP tool names map to sandbox identifiers. |

`McpConnectionLike` is the connection's shape, as a trait. Only `call_tool(name, arguments)` is required. It returns the raw `CallToolResult` as JSON, and the connector unwraps it. An `isError` result becomes an `Err` with the text. Otherwise `structuredContent` wins, then text content (parsed as JSON when it parses). The optional methods are `name`, `instructions`, `tools` and `fetch_tools`. The library has no connection that talks to a real server. The `ptc` binary has its own, built on `rmcp`, which isn't part of the library.

Sandbox sees one method per MCP tool:

```js
github.list_pull_requests({ owner, repo, state });
github.search_issues({ query });
```

### In `ptc serve`

You don't write a connector to use MCP servers with `ptc serve`. Each `[servers.<name>]` entry in the config becomes an `McpConnector`. ptc reads the config from `--config`, then `PTC_CONFIG`, then `~/.ptc/config.toml`:

```toml
[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "<token>" }
requires_approval = ["create_issue"]

[servers.docs]
url = "https://example.com/mcp"
headers = { Authorization = "Bearer <token>" }
```

| Key | Meaning |
| --- | --- |
| `command`, `args`, `env`, `cwd` | Start a server and talk to it over stdio. |
| `url`, `headers` | Reach a server over streamable HTTP. Add a token in `headers` if the server accepts one, or sign in through the browser (below). |
| `disabled` | Set `true` to skip the entry. |
| `requires_approval` | Tool names that need approval, as the server lists them. See [approvals](approvals.md). |

Set exactly one of `command` and `url`. The name after `servers.` is sanitized into a JavaScript identifier for scripts (`aws-mcp` becomes `aws_mcp`; ptc notes the change on stderr, and if two names sanitize alike the first by name order is kept). In `--durable` mode the result can't be `codemode`.

A `url` server that needs a browser sign-in (OAuth) is signed in with `ptc auth login <server>`. ptc finds the server's sign-in details, registers itself as a client named `ptc`, and opens your browser (`--no-browser` prints the address instead). The browser comes back to a one-request listener on `127.0.0.1`. `ptc auth status` shows what is signed in (with each server's origin only, never its path or query, which can hold a key), and `ptc auth logout <server>` deletes a sign-in. Servers that don't offer dynamic client registration aren't supported.

A `command` server inherits ptc's whole environment, plus the `env` in its entry. Keep the config file mode 0600: it can hold tokens, and ptc warns once on stderr if group or others can open it. See [SECURITY.md](../SECURITY.md).

`ptc auth logout` deletes the local sign-in only; it does not revoke the token at the server, so revoke it in the service's own settings if you need to.

The tokens are stored one file per server in an `auth/` folder next to the config file (`~/.ptc/auth/` by default). The folder is mode 0700 and each file 0600, and ptc refuses to use a folder that group or others can open. A stored sign-in takes the place of an `Authorization` header in `headers`; other headers are still sent. `ptc serve` renews the token on its own, and two `ptc serve` processes share a lock so they don't both spend one refresh token. ptc never prints a token.

An entry that is wrong is skipped, with one line on stderr, and the rest carry on. That covers a bad name, both or neither of `command` and `url`, a `url` server that is not signed in (``needs a sign-in: run `ptc auth login <server>` ``), a signed-in server whose sign-in no longer works (``its sign-in has expired or was revoked: run `ptc auth login <server>` ``), a server that fails to start or list its tools (a stdio server's last stderr lines, with secrets hidden, are added to that line so it says why), and a misspelt or unknown `requires_approval` (see [approvals](approvals.md)). A config file that isn't valid TOML, or has a wrongly typed value under `[servers]`, is different: it stops `ptc serve` with an error that names the line.

What the script sees depends on the mode:

- **Plain `ptc serve`** has one `code` tool. Scripts call `codemode.<server>_<tool>()`, such as `codemode.github_list_pull_requests({ ... })`. Tools in `requires_approval` are left out.
- **`ptc serve --durable`** makes each server a global: `github.list_pull_requests({ ... })`. Scripts also get `codemode.search` and `codemode.describe`. The host sees the tools `code`, `approve`, `reject`, `pending` and `save_snippet`, and ptc keeps runs in a SQLite file under `--db-dir` (default `~/.ptc/runtime`). That directory holds tool arguments and results in plain text, so ptc creates it readable by its owner only and refuses to start if group or others can open it.

`ptc serve` has no OpenAPI or tool-set entries. Those are library-only.

## OpenApiConnector

Wraps an OpenAPI spec. The base reads the spec **once, host-side** and derives one typed tool **per operation**, so the model calls operations directly (`stripe.CreatePaymentIntent({ body: { amount, currency } })`). They are discoverable through `codemode.search` and `codemode.describe` with real input types. Deriving on the host costs zero prompt tokens. Implement two methods:

- `spec()` returns the OpenAPI document (used to derive operations).
- `request()` performs an authenticated request.

ptc has no HTTP client of its own, so `request()` uses whichever you add. This one uses `reqwest` (with its `json` and `query` features). Wrap the type in an `OpenApiConnectorHost`:

```rust
use ptc::connectors::{OpenApiConnector, OpenApiConnectorHost, OpenApiRequestOptions};
use ptc::executor_types::BoxFuture;
use serde_json::{Map, Value};

pub struct StripeConnector;

impl OpenApiConnector for StripeConnector {
    fn name(&self) -> String {
        "stripe".into()
    }

    fn instructions(&self) -> Option<String> {
        Some("Use for Stripe payments. Call the per-operation tools directly.".into())
    }

    fn spec(&self) -> BoxFuture<'_, Result<Map<String, Value>, String>> {
        // `stripe_spec()` returns the OpenAPI document as a JSON object.
        Box::pin(async move { Ok(stripe_spec()) })
    }

    fn request(&self, options: OpenApiRequestOptions) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let key = std::env::var("STRIPE_KEY").map_err(|_| "STRIPE_KEY is not set")?;
            let method = options.method.as_deref().unwrap_or("GET");
            let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
            let url = format!("https://api.stripe.com{}", options.path);
            let mut request = reqwest::Client::new().request(method, url).bearer_auth(key);
            if let Some(params) = &options.params {
                request = request.query(params);
            }
            if let Some(body) = &options.body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|e| e.to_string())?;
            response.json::<Value>().await.map_err(|e| e.to_string())
        })
    }
}

pub fn stripe() -> OpenApiConnectorHost<StripeConnector> {
    OpenApiConnectorHost::new(StripeConnector)
}
```

| Method | Purpose |
| --- | --- |
| `spec()` | Required. Return the OpenAPI spec document. Operations are derived from it. |
| `request(options)` | Required. Perform an authenticated request. Receives `OpenApiRequestOptions { path, method, params, body, headers }`. |
| `expose_spec()` | Optional. Return `true` to also expose the raw `spec` document as a tool. Off by default. |

Each derived tool takes a single object. Its top-level keys are the operation's path, query and header parameters, plus a `body` key when the operation has a JSON request body. The base substitutes path params and hands `request()` a clean `OpenApiRequestOptions`. Local `$ref`s in the spec are inlined so the generated input types are usable. A low-level `request` tool is also exposed as an escape hatch for operations a derived tool can't reach.

Sandbox sees:

```js
// Path params are substituted; the body is a typed object under `body`.
const intent = await stripe.CreatePaymentIntent({
  body: { amount: 2000, currency: "usd" },
});

// Escape hatch, if needed:
const raw = await stripe.request({
  path: "/v1/charges",
  method: "GET",
});
```

## Constructor convention

Constructors are for **dependencies**: connections, tokens, clients. Service identity and behavior come from trait methods, not constructor config.

```rust
use std::sync::Arc;

use ptc::connectors::{McpConnectionLike, McpConnector, OpenApiConnector, OpenApiRequestOptions};
use ptc::executor_types::BoxFuture;
use serde_json::{Map, Value};

// Good: the constructor receives a dependency.
pub struct GithubWithConn {
    conn: Arc<dyn McpConnectionLike>,
}

impl GithubWithConn {
    pub fn new(conn: Arc<dyn McpConnectionLike>) -> Self {
        Self { conn }
    }
}

impl McpConnector for GithubWithConn {
    fn name(&self) -> String {
        "github".into()
    }

    fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
        Box::pin(async move { Ok(self.conn.clone()) })
    }
}

// Also good: reads from the environment.
pub struct StripeFromEnv;

impl OpenApiConnector for StripeFromEnv {
    fn name(&self) -> String {
        "stripe".into()
    }

    fn spec(&self) -> BoxFuture<'_, Result<Map<String, Value>, String>> {
        Box::pin(async move { Ok(stripe_spec()) })
    }

    fn request(&self, _options: OpenApiRequestOptions) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            // Reads STRIPE_KEY from the environment, then calls the API.
            let _key = std::env::var("STRIPE_KEY").map_err(|e| e.to_string())?;
            Ok(Value::Null)
        })
    }
}
```
