# Approvals

_Adapted from Code Mode's docs/codemode/approvals.md (@cloudflare/codemode 0.5.9, MIT). Where ptc differs, this page says so._

A tool with `requires_approval: true` pauses the run when the model's code calls it (the run aborts), the action is recorded as pending, and the user is asked to approve. On approval the execution **continues via replay**. See [Runtime](runtime.md) for the mechanism.

In `ptc serve --durable`, you mark tools in the config and the host's permission prompt on the `approve` tool is the user's check. In the library, you mark tools on the connector and drive approval through the runtime handle.

## Marking tools

On a custom connector, set it on the tool itself:

```rust
use ptc::connectors::base::{ConnectorState, connector_execute};
use ptc::executor_types::BoxFuture;
use ptc::{CodemodeConnector, ConnectorTool, ConnectorTools};
use serde_json::json;

struct Github {
    state: ConnectorState,
}

impl CodemodeConnector for Github {
    fn name(&self) -> String {
        "github".into()
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        Box::pin(async move {
            let mut tools = ConnectorTools::new();
            tools.insert(
                "create_issue".into(),
                ConnectorTool {
                    description: Some("Create a GitHub issue.".into()),
                    input_schema: None,
                    output_schema: None,
                    requires_approval: true,
                    replay: None,
                    execute: connector_execute(|args, _ctx| async move {
                        Ok(json!({ "number": 7, "args": args }))
                    }),
                    revert: None,
                },
            );
            Ok(tools)
        })
    }
}
```

On a derived connector (MCP, OpenAPI), decorate through the `tool(name, t)` hook. `name` is the sandbox name, so `create-issue` arrives as `create_issue`:

```rust
use std::sync::Arc;

use ptc::connectors::{McpConnectionLike, McpConnector};
use ptc::executor_types::BoxFuture;
use ptc::ConnectorTool;

struct GithubMcp {
    conn: Arc<dyn McpConnectionLike>,
}

impl McpConnector for GithubMcp {
    fn name(&self) -> String {
        "github".into()
    }

    fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
        Box::pin(async move { Ok(self.conn.clone()) })
    }

    fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
        if name == "create_issue" || name == "merge_pull_request" {
            return ConnectorTool {
                requires_approval: true,
                ..t
            };
        }
        t
    }
}
```

`requires_approval: true` is the entire surface. Mark only what needs a human. Everything else executes immediately and is still recorded in the durable log for replay and audit.

### In `ptc serve`

`ptc serve` builds an MCP connector for each `[servers.<name>]` entry, so you list the gated tools in the config instead. Use each tool's name as the server lists it:

```toml
[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "<token>" }
requires_approval = ["create_issue", "merge_pull_request"]
```

ptc reads the config from `--config`, then `PTC_CONFIG`, then `~/.ptc/config.toml`. Nothing is gated unless you list it. The two modes treat a listed tool differently:

- **Plain `ptc serve`** has no approvals, so it leaves listed tools out. Scripts can't see them or call them.
- **`ptc serve --durable`** pauses the run when a script calls a listed tool, and the host sees the `approve`, `reject` and `pending` tools described below.

A typo fails closed. ptc skips the whole server, with one line on stderr, if:

- the server has a key that looks like a misspelt `requires_approval` (it starts with "requir", or contains "approv" or "aprov"), such as `require_approval`;
- `requires_approval` names a tool the server doesn't list;
- `requires_approval` has an empty entry.

That is per server. A config file that isn't valid TOML, or has a wrongly typed value under `[servers]`, stops `ptc serve` with an error that names the line.

Tools that aren't listed run without asking, including tools a server adds later.

## Flow

```
Model calls code({ code }) where code calls github.create_issue(...)
  → runtime logs calls; create_issue requires approval → run pauses
  → tool returns { status: "paused", executionId, pending: [...] }

Agent shows the pending action to the user.
User approves.

Agent calls approve({ executionId, seq, connector, method, args })
  → runtime replays the log, runs create_issue for real, continues
  → returns { status: "completed", result } (or pauses again at the next action)
```

The model writes code as if the call returns normally. It doesn't see a provisional result. The run simply pauses and resumes transparently across the approval.

In `ptc serve --durable`, each server is a global, so the script calls `demo.greet({ name: "Ada" })`. The library names the global after the connector's `name()`.

## Tool output

Execution outcomes are returned, not thrown. A sandbox error or a replay divergence comes back as `status: "error"` (and is recorded on the execution), so the agent loop is never broken by an error. In Rust, the outcome is an enum:

```rust
// From ptc::ProxyToolOutput and ptc::PendingAction (excerpt; the serde attributes are left out).
pub enum ProxyToolOutput {
    Completed {
        execution_id: String,
        result: Option<Value>,
        logs: Option<Vec<String>>,
        calls: Option<Vec<Option<ToolLogEntry>>>,
    },
    Paused {
        execution_id: String,
        pending: Vec<PendingAction>,
        calls: Option<Vec<Option<ToolLogEntry>>>,
    },
    Error {
        execution_id: String,
        error: String,
        logs: Option<Vec<String>>,
        calls: Option<Vec<Option<ToolLogEntry>>>,
    },
}

pub struct PendingAction {
    pub execution_id: String,
    pub seq: i64,
    pub connector: String,
    pub method: String,
    pub args: Option<Value>,
}
```

Serialized, the fields are camelCase (`executionId`) and `status` is `"completed"`, `"paused"` or `"error"`.

Every outcome of a pass that ran also carries `calls`: the execution's [tool-call log](runtime.md#the-tool-call-log) as it stands at the end of the pass. It has each connector call and `codemode.step`, with args, recorded result, approval requirement, and state. Render it to show the user what a run actually did, and what is still pending, without a separate `executions()` round trip. Some errors come back before any pass runs, with `calls` absent: code over 1,000,000 characters (its `executionId` is empty), a connector the run needs that isn't configured, and `approve` on a run that isn't paused.

Where ptc differs:

- **Results are JSON.** A result crosses the sandbox boundary as JSON. A `Uint8Array` or `ArrayBuffer` arrives as a codec envelope, where Code Mode hands its host the real value. A `BigInt` can't be passed as an argument; it becomes an envelope only in the script's final result. See [Runtime](runtime.md).
- **The MCP reply leaves out `calls`.** `ptc serve --durable` returns the rest of the outcome as JSON text. `isError` is set when the run ends in `status: "error"`.
- **Durable results are truncated.** In `ptc serve --durable`, a completed run's `result` is cut to Code Mode's response budget before the host sees it. The log keeps the full value. In the library, results are only shaped if you pass `transform_result`.

## Resolving approvals

The agent drives resolution through the runtime handle. Here `dir` is a private directory for the database, and `Github` is the connector above:

```rust
use std::sync::Arc;

use ptc::proxy_tool::FacetHost;
use ptc::{
    CodemodeApproveOptions, CodemodeRejectOptions, CodemodeRollbackOptions,
    CreateCodemodeRuntimeOptions, ProxyToolInput, ProxyToolOutput, QuickJsExecutor,
    QuickJsExecutorOptions, create_codemode_runtime,
};

let runtime = create_codemode_runtime(CreateCodemodeRuntimeOptions {
    ctx: Arc::new(FacetHost::directory(&dir)),
    connectors: vec![Arc::new(Github { state: ConnectorState::default() })],
    executor: Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default())),
    name: None,
    max_executions: None,
    transform_result: None,
})?;

let out = runtime
    .execute(ProxyToolInput {
        code: r#"async () => await github.create_issue({ title: "Bug" })"#.into(),
    })
    .await?;
let ProxyToolOutput::Paused { execution_id, pending, .. } = out else {
    return Err("expected a pause".into());
};

// List actions awaiting approval, for approval UIs. With no execution id this
// aggregates across every paused run, so concurrent approvals all show up.
let waiting = runtime.pending(None).await?;

// Approve the pending action(s) and continue.
let outcome = runtime
    .approve(CodemodeApproveOptions { execution_id: execution_id.clone() })
    .await?;

// Reject: ends the execution. This does NOT undo actions already applied
// earlier in the same run; call rollback() for that. It returns false if the
// action was no longer pending (approved or rejected elsewhere). Check it
// before telling the user the run was rejected, because the action may have
// executed.
let terminated = runtime
    .reject(CodemodeRejectOptions { seq: pending[0].seq, execution_id: execution_id.clone() })
    .await?;

// Roll back applied actions in reverse order.
runtime
    .rollback(CodemodeRollbackOptions { execution_id })
    .await?;
```

Every lifecycle call targets an explicit `execution_id`. There is no implicit "current run", which would be racy when several runs are in flight. Get the id from `pending()`, from `executions()`, or from the tool's own output, which carries `executionId` on every outcome of a pass that ran.

`approve()` is a **safe no-op on a run that is no longer paused.** Approval UIs are racy: the run may have completed, been rejected, or been rolled back in another window, or by another operator, between the moment the queue was rendered and the moment someone clicks. In that case `approve()` does not revive the run (which would re-offer a rejected action or re-apply rolled-back effects). It returns `ProxyToolOutput::Error` with the message `Execution "<id>" is not paused (status: completed); only a paused run can be approved.` and changes nothing. Treat that outcome as "this run already moved on, refresh the queue", not as an execution failure. Only a `paused` run can be resumed.

### From the MCP host

`ptc serve --durable` wires these calls to MCP tools, next to `code`. There are five tools in all: `code`, `approve`, `reject`, `pending` and `save_snippet`. `rollback` isn't one of them: it runs each tool's `revert`, and an MCP tool has none.

- **`pending`** takes an optional `executionId` and lists the actions waiting for the user. It is read-only. It lists every paused run in the database, not only this session's.
- **`approve`** takes `executionId`, `seq`, `connector`, `method` and `args`, exactly as `pending` or the paused reply shows them. Leave `args` out if the action has none. It is marked destructive.
- **`reject`** takes `executionId`, and `seq` when the run has more than one pending action. Without `seq` it rejects the run's only pending action; if nothing is pending it says so, and if several are it lists them and asks for `seq`. It returns `{"rejected": true}`. If the action was no longer pending, it returns `{"rejected": false, ...}` with a reason that says the action may have run.

Where `approve` differs from the library's `approve()`: **it repeats the pending action, and the action must match exactly.** The host's permission prompt shows the tool's arguments, so the user sees what they approve, not just an id. ptc refuses the call, and approves nothing, unless the run has a pending action with that same `executionId`, `seq`, `connector`, `method` and `args`. Args compare as JSON values, so key order doesn't matter. Absent args match only absent args. The refusal says `The action does not match what is pending, so nothing was approved`, and shows what is pending. ptc runs one `approve` at a time, so two identical calls can't approve the next gated action unseen.

The same rule holds on resume. The resumed run replays the script, and a pending call's args must match the recorded ones exactly. If the script computed different args this time (with `Math.random()`, say), the run ends as diverged with `status: "error"`. Wrap nondeterministic values in `codemode.step(name, fn)`. Code Mode skips the args check when either side is missing. ptc doesn't, for a pending call.

The only check is the host's permission prompt on `approve`. The tool's description tells the model to ask the user first, but those are only words. If `approve` is allow-listed (for example by `mcp__ptc__*`), or the host runs without prompts, the model can approve its own calls.

**In Codex,** `approve` asks a human, so under `approval_policy = "never"`, or in `codex exec`, it can't run. A run paused there is approved from Claude Code, which shares the runtime database, or from Codex run with `-c approval_policy="on-request"`. `ptc mcp install --client codex --durable` prints the per-tool `approval_mode` settings: `approve` for `code`, `pending`, `reject` and `save_snippet`, and `prompt` for `approve`.

Paused runs that nobody answers are expired when `ptc serve --durable` starts. A run left paused for more than 24 hours is marked rejected.

## Rollback

Rollback reverts **all** applied actions that have a `revert`, not only approval-gated ones, in reverse order. Define `revert` on the tool. It returns whether a revert actually ran, and the runtime marks only those entries as reverted:

```rust
use ptc::connectors::base::{connector_execute, connector_revert};
use ptc::ConnectorTool;
use serde_json::json;

let create_issue = ConnectorTool {
    description: Some("Create a GitHub issue.".into()),
    input_schema: None,
    output_schema: None,
    requires_approval: true,
    replay: None,
    execute: connector_execute(|args, _ctx| async move {
        Ok(json!({ "number": 7, "args": args }))
    }),
    revert: Some(connector_revert(|_args, result, _ctx| async move {
        let number = result.as_ref().and_then(|r| r["number"].as_i64());
        println!("closing issue {number:?}");
        Ok(())
    })),
};
```

Tools without a `revert` are skipped, as are reads. Rollback is independent of approval: a non-approval write with a `revert` is still undone. `ptc serve` can't roll back, because the MCP servers it wraps have no `revert`.

## Comparison with Gatekeeper

ptc has no Gatekeeper, so there is nothing to compare. Approvals work as in Code Mode: the run aborts at the gated call and replays on approval.
