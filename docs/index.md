# Codemode

_Adapted from Code Mode's docs/codemode/index.md (@cloudflare/codemode 0.5.9, MIT). Where ptc differs, this page says so._

Codemode lets a model use external systems by **writing JavaScript** instead of making individual tool calls. The model gets one tool, `code`, that runs its script in a sandbox. Inside the sandbox, every integration you configured is available as a global. In the durable runtime, a four-method platform SDK handles discovery, side effects and reuse.

The developer configures connectors and a runtime (see below). The model writes this:

```js
const matches = await codemode.search("pull request");
const docs = await codemode.describe(matches.results[0].path);
const prs = await github.list_pull_requests({
  owner: "cloudflare",
  repo: "agents"
});
```

## Why we think this is a good idea

**Tool descriptions don't scale.** The classic approach generates types for every tool and puts them all in the tool description. Ten tools is fine. A GitHub MCP server plus a Stripe spec plus an internal API is thousands of prompt tokens the model pays for on every request, mostly for tools it won't call. Codemode moves discovery _inside the sandbox_: `codemode.search` and `codemode.describe` return results into the running code, not into the context window. The model pulls exactly the type information it needs, when it needs it.

**Models are better at code than at tool protocols.** Filtering, joining, retrying, looping over pages: in tool-call style each step is a round trip through the model. In code it's just code. One sandbox run can do what would otherwise take a dozen tool calls.

**Real work needs durable state.** Creating issues, sending messages, merging PRs: these need human approval and an audit trail. Those concerns have one home, the runtime, instead of being rebuilt per app. The model's code pauses at an approval-required call and continues after approval as if nothing happened.

## The pieces

| Piece          | What it is                                                                                                                                         | State                                         |
| -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------- |
| **Executor**   | Runs a block of code once in an isolated sandbox. In ptc that is `QuickJsExecutor`, a fresh QuickJS runtime per run                                | None: deliberately stateless and replaceable  |
| **Connectors** | Types that bridge an external service (MCP server, OpenAPI spec, tool set, anything custom) into the sandbox as a global                           | Own their connection and credentials          |
| **Runtime**    | The thing you hold onto: `runtime.tool()` for the model, `pending`/`approve`/`reject`/`rollback` for your app, and a durable log in a SQLite file  | Durable: survives restarts                    |

The sandbox itself has **no network access**. Model code cannot `fetch`; every effect goes through a connector (which routes through the runtime's log) or through `codemode.step`. The tools behind a connector can reach the network, because the MCP servers you wrap run outside the sandbox. See [SECURITY.md](../SECURITY.md). It also has no files, no environment and no `TextEncoder`, `URL`, `crypto` or `setInterval`. It does have `console`, `setTimeout`, `btoa` and `atob`.

## Configure it (developer)

There are two ways in. `ptc serve` needs no Rust. The library is for building your own host.

### With `ptc serve`

`ptc serve` serves one MCP server over stdio, for Claude Code or Codex to start. It connects to the MCP servers in your config file and hands the model one `code` tool.

The config is TOML, with one `[servers.<name>]` table per MCP server. ptc looks for it at `--config <path>`, then at the `PTC_CONFIG` environment variable, then at `~/.ptc/config.toml`. A missing file means no servers. A `command` server inherits ptc's whole environment as well as its `env`, and ptc warns on stderr if the file is open to group or others (keep it mode 0600).

```toml
[servers.github]
url = "https://example.com/mcp"
headers = { Authorization = "Bearer <token>" }
requires_approval = ["create_issue"]

[servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]
env = { LOG_LEVEL = "warn" }
cwd = "/path/to/project"

[servers.old]
command = "old-server"
disabled = true
```

Each server takes these keys:

- `command`, with `args`, `env` and `cwd`: start a local server over stdio.
- `url`, with `headers`: reach a remote server over streamable HTTP.
- `disabled`: skip the server.
- `requires_approval`: a list of the server's tool names that need a human (see [Approvals](./approvals.md)).

Set exactly one of `command` and `url`. A server name that isn't a JavaScript identifier is sanitized (`aws-mcp` is `aws_mcp`, so scripts call `codemode.aws_mcp_<tool>`, or `aws_mcp.<tool>` in durable mode) and ptc says so on stderr; if two names sanitize alike, the first by name order is kept and the other is skipped. In durable mode `codemode` is reserved for the SDK. ptc fails closed on a config mistake in one server: it leaves that server out and prints one line on stderr saying why. A key that looks like a misspelt `requires_approval` (it starts with "requir", or contains "approv" or "aprov"), a `requires_approval` entry the server doesn't list, or an empty `requires_approval` entry, skips that server. Other unknown keys are ignored. A file that isn't valid TOML, or has a wrongly typed value under `[servers]`, stops `ptc serve` with an error that names the line.

Register it with your coding agent:

```sh
claude mcp add --scope user ptc -- ptc serve    # Claude Code
# Codex: add [mcp_servers.ptc] with command = "ptc" and args = ["serve"]
# to ~/.codex/config.toml
# (`ptc mcp install --client codex` prints it, with the approval_mode tables
# Codex needs to run ptc's tools)
```

**Plain mode** is `ptc serve` on its own. The model gets one `code` tool, and every upstream tool is a method on the `codemode` namespace, named `<server>_<tool>`:

```js
async () => {
  const prs = await codemode.github_list_pull_requests({
    owner: "cloudflare",
    repo: "agents"
  });
  return prs.length;
};
```

Plain mode has no approvals, no log, and none of `codemode.search`, `describe`, `step` or `run`. Tools listed in `requires_approval` are left out, so scripts can't see or call them. The `--timeout <ms>` flag sets the execution timeout (60,000 by default).

**Durable mode** is `ptc serve --durable`. Each server is its own global (`github.list_pull_requests()`), every run is recorded in SQLite, and the sandbox SDK below is available. `--db-dir <path>` picks where the database lives (the default is `~/.ptc/runtime`). The directory must be private to you: ptc creates it with mode 0700, and refuses to start on an existing one that group or others can open. The MCP host sees five tools:

- `code`: run a script.
- `approve`, `reject` and `pending`: the approval loop.
- `save_snippet`: promote a run to a [snippet](./snippets.md).

```sh
claude mcp add --scope user ptc -- ptc serve --durable
```

### With the library

The three steps below are the Rust version of Code Mode's setup. Connectors, the runtime handle and the executor are the same pieces.

**1. Add the Vite plugin.** ptc doesn't have one, and doesn't need one. Code Mode's plugin exports a Durable Object facet class. ptc's `FacetHost` opens one SQLite file per runtime name in a directory you choose.

**2. Write a connector**, one type per service. Mark only the tools that need a human; everything else executes immediately:

```rust
use std::sync::Arc;

use ptc::executor_types::BoxFuture;
use ptc::{ConnectorTool, McpConnectionLike, McpConnector};

struct GithubConnector {
    connection: Arc<dyn McpConnectionLike>,
}

impl McpConnector for GithubConnector {
    fn name(&self) -> String {
        "github".to_string()
    }

    fn instructions(&self) -> Option<String> {
        Some("Use for GitHub repositories, issues, and pull requests.".to_string())
    }

    fn create_connection(&self) -> BoxFuture<'_, Result<Arc<dyn McpConnectionLike>, String>> {
        Box::pin(async move { Ok(Arc::clone(&self.connection)) })
    }

    fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
        if name == "create_issue" {
            ConnectorTool {
                requires_approval: true,
                ..t
            }
        } else {
            t
        }
    }
}
```

**3. Create a runtime** and hand the model `runtime.tool(None)`. Wrap the connector in `McpConnectorHost` first:

```rust
use std::path::Path;
use std::sync::Arc;

use ptc::proxy_tool::FacetHost;
use ptc::{
    CodemodeRuntimeHandle, CreateCodemodeRuntimeOptions, McpConnectionLike, McpConnectorHost,
    QuickJsExecutor, QuickJsExecutorOptions, create_codemode_runtime,
};

fn build_runtime(
    connection: Arc<dyn McpConnectionLike>,
    dir: &Path,
) -> Result<Arc<dyn CodemodeRuntimeHandle>, String> {
    create_codemode_runtime(CreateCodemodeRuntimeOptions {
        ctx: Arc::new(FacetHost::directory(dir)),
        executor: Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default())),
        connectors: vec![Arc::new(McpConnectorHost::new(GithubConnector {
            connection,
        }))],
        name: None,
        max_executions: None,
        transform_result: None,
    })
}
```

Approval handling is two calls on the handle: `pending` and `approve`.

```rust
use ptc::{CodemodeApproveOptions, CodemodeRuntimeHandle, ProxyToolInput, ProxyToolOutput};

async fn run_and_approve(
    runtime: &dyn CodemodeRuntimeHandle,
    code: &str,
) -> Result<ProxyToolOutput, String> {
    let tool = runtime.tool(None)?;
    let output = tool
        .execute(ProxyToolInput {
            code: code.to_string(),
        })
        .await?;
    match output {
        ProxyToolOutput::Paused { execution_id, .. } => {
            // Show `runtime.pending(Some(&execution_id))` to the user. If they say yes:
            runtime
                .approve(CodemodeApproveOptions { execution_id })
                .await
        }
        other => Ok(other),
    }
}
```

That's the whole developer surface: a connector type, `create_codemode_runtime`, and the runtime handle. The handle is the control plane: `tool()` for the model, `pending()`, `approve()`, `reject()` and `rollback()` for approvals, `executions()` for the audit trail, and `save_snippet()`, `snippets()` and `delete_snippet()` for curating what the model gets to reuse.

The library's `approve` takes only an execution id. The `approve` tool that `ptc serve --durable` exposes is stricter: the caller must repeat the pending action, so the host's permission prompt shows what is being approved. See [Approvals](./approvals.md).

`runtime.tool(None)` returns a `CodemodeTool` with a `description`, an `input_schema` (`{ code: string }`) and an async `execute`. ptc depends on no AI SDK. `CodemodeTool` is a plain struct, and `ProxyToolInputSchema` stands in for the Standard Schema object. `create_code_tool` and `ai_tools` follow Code Mode's `ai.ts`.

## Use it (what the model writes)

In durable mode the sandbox SDK is four methods (discover, learn, do-once, reuse), plus one global per connector:

```js
async () => {
  // discover: ranked search over connector methods and saved snippets
  const matches = await codemode.search("open pull requests");

  // learn: TypeScript docs for one method, fetched on demand, not pre-dumped
  const docs = await codemode.describe(matches.results[0].path);

  // act: connector methods are globals
  const prs = await github.list_pull_requests({
    owner: "cloudflare",
    repo: "agents",
    state: "open"
  });

  // do-once: anything nondeterministic goes in a step so replay is exact
  const stamp = await codemode.step("now", () => Date.now());

  return { count: prs.length, stamp };
};
```

Once a run is saved with `save_snippet("open-prs", ...)`, the model finds it via `codemode.search` and re-runs it by name:

```js
async () => {
  return await codemode.run("open-prs", {
    owner: "cloudflare",
    repo: "agents"
  });
};
```

`codemode.describe` returns TypeScript type declarations as text, so the model can read the shape of a tool's input. The model's own code stays JavaScript.

When the code hits an approval-required method (`github.create_issue`), the run pauses and the tool returns `{ status: "paused", executionId, pending }`. After approval, the same code re-runs: completed calls replay from the durable log, the approved action executes for real, and the script continues. The model never writes pause or resume logic.

## How the code actually runs

`runtime.tool()` builds the sandbox per run. It opens the runtime's SQLite file, exposes each connector as a global, injects the `codemode` SDK, and hands the code to the executor. Every connector call routes through the runtime first (replay it, execute it, or pause), so the durable log is always the source of truth:

```
sandbox: github.create_issue(args)
  → runtime.decide("github", "create_issue", args)   // replay | execute | pause
  → connector.execute_tool(...)                      // only on execute
  → runtime.record_result(...)                       // logged for replay and audit
```

## Docs

ptc has no separate AI SDK page, and no Vite plugin page: ptc has no Vite plugin.

- [Connectors](./connectors.md): write one type per service; MCP, OpenAPI, tool-set and custom bases
- [Runtime](./runtime.md): both API surfaces (handle and sandbox SDK), the durable log, abort-and-replay
- [Approvals](./approvals.md): annotations, the pause and resume flow, the `approve` tool
- [Snippets](./snippets.md): scripts that get saved and reused
