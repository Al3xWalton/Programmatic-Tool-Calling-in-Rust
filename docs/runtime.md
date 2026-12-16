# Runtime

_Adapted from Code Mode's docs/codemode/runtime.md (@cloudflare/codemode 0.5.9, MIT). Where ptc differs, this page says so._

The **Executor** is a simple, stateless sandbox: it runs a block of code once and dispatches tool calls back. The **Runtime** wraps an executor and makes execution durable.

**Why this exists:** approvals can take minutes or hours, and the process that asked can exit meanwhile. A model may write a script that reads data, asks to create an issue, and continues after the user approves, possibly in a different session after ptc restarted. That needs durable state, which cannot live in the executor or in a single request. The runtime is where it lives.

The public runtime handle owns the executor and connectors for the current process. Behind it, `CodemodeRuntime` owns the durable state: the tool-call log, pending approvals and snippets, in a SQLite file. In Code Mode that is a Durable Object facet. In ptc it is `<dir>/codemode-<name>.sqlite`.

Everything on this page is the library API, except where it names `ptc serve --durable`. That command builds one runtime, with the default name, over the servers in your config. See [Codemode](./index.md#with-ptc-serve) for its flags.

## Configure

```rust
use std::path::Path;
use std::sync::Arc;

use ptc::proxy_tool::FacetHost;
use ptc::{
    CodemodeConnector, CodemodeRuntimeHandle, CreateCodemodeRuntimeOptions, QuickJsExecutor,
    QuickJsExecutorOptions, create_codemode_runtime,
};

fn configure(
    dir: &Path, // where the SQLite files live
    connectors: Vec<Arc<dyn CodemodeConnector>>, // for example [github, repo_api]
) -> Result<Arc<dyn CodemodeRuntimeHandle>, String> {
    create_codemode_runtime(CreateCodemodeRuntimeOptions {
        ctx: Arc::new(FacetHost::directory(dir)),
        executor: Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default())),
        connectors,
        name: None,
        max_executions: None,
        transform_result: None,
    })
}
```

`create_codemode_runtime` returns `Err` with a message when the connector set is invalid: a name used twice, or the reserved name `codemode`. Use `FacetHost::in_memory()` for a runtime that lasts only as long as the host.

| Handle method                                    | Purpose                                                                                                                                         |
| ------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `runtime.tool(options)`                          | The model-facing `CodemodeTool`: a description, an input schema (`{ code }`) and an async `execute`                                             |
| `runtime.execute(input)`                         | Run code directly, without building a tool first                                                                                                |
| `runtime.search(query)` / `runtime.describe(target)` | Search connector methods and snippets, then fetch one target's on-demand TypeScript documentation                                           |
| `runtime.pending(execution_id)`                  | Actions awaiting approval. `None` aggregates all paused runs                                                                                    |
| `runtime.approve(options)`                       | Approve the pending action and continue via replay                                                                                              |
| `runtime.reject(options)`                        | Reject a pending action; ends the execution. Returns `false` if it was a no-op (action no longer pending: approved or rejected elsewhere)       |
| `runtime.rollback(options)`                      | Revert applied actions in reverse order via each tool's `revert`                                                                                |
| `runtime.expire_paused(options)`                 | Expire stale awaiting-approval runs and reclaim their resources                                                                                 |
| `runtime.executions(limit)`                      | All executions, newest first: the audit trail                                                                                                   |
| `runtime.delete_execution(id)` / `prune_executions(keep)` | Drop one execution / keep only the newest N terminal ones                                                                              |
| `runtime.save_snippet(name, options)`            | Promote an execution's script to a reusable [snippet](./snippets.md)                                                                            |
| `runtime.snippets()` / `runtime.delete_snippet(name)` | List / remove saved snippets                                                                                                               |

Every method except `tool()` is async and returns `Result<_, String>`; the string is the error's message. Optional arguments are `Option`s.

`execute()`, `search()` and `describe()` expose the same runtime to hosts that don't use the model-facing tool:

```rust
use ptc::{CodemodeRuntimeHandle, ProxyToolInput};

async fn search_and_execute(
    runtime: &dyn CodemodeRuntimeHandle,
    code: String,
) -> Result<(), String> {
    let found = runtime.search("pull request").await?;
    println!("{} results, truncated: {}", found.total, found.truncated);

    let ran = runtime.execute(ProxyToolInput { code }).await?;
    println!("{ran:?}");
    Ok(())
}
```

`ptc serve --durable` doesn't register separate `search` and `execute` tools. The host sees one `code` tool, and the model searches from inside its script with `codemode.search`.

Search and describe results mark methods with `requiresApproval: true` when their connector annotation requires it.

## The sandbox API (`codemode.*`)

The runtime also provides the model's API. Inside the sandbox, `codemode` is a global with four methods: discover, learn, do-once, reuse.

| Sandbox method               | Purpose                                                                  |
| ---------------------------- | ------------------------------------------------------------------------ |
| `codemode.search(query)`     | Ranked search across connector methods and saved snippets                |
| `codemode.describe(target)`  | TypeScript docs for a connector, method, or snippet, fetched on demand   |
| `codemode.step(name, fn)`    | Run a side-effectful or nondeterministic closure once; replay its result |
| `codemode.run(name, input?)` | Run a [snippet](./snippets.md) that was saved                            |

Connector methods appear next to it as their own globals (`github.list_pull_requests(...)`). Only `ptc serve --durable` and the library have these. Plain `ptc serve` has no runtime: its scripts see `codemode.<server>_<tool>(...)` and nothing else.

**Why discovery lives in the sandbox:** the alternative is generating types for every tool and putting them all in the tool description, which floods the context as the tool count grows. `search` and `describe` return results **into the running code**, not into the prompt. The model pays for exactly the type information it asks for.

```js
const matches = await codemode.search("pull request");
// { results: [{ path: "github.list_pull_requests", connector: "github", method: "list_pull_requests", description, requiresApproval, kind: "method", score }, ...], total, truncated }
// `description` and `requiresApproval` appear when the connector gives them. `score` is a ranking integer.
// A snippet hit has kind: "snippet", connector: "snippet", and its name as both path and method.

const docs = await codemode.describe("github.list_pull_requests");
// { path, description, types: "type ListPullRequestsInput = { owner: string; ... }", kind: "method" }
```

`describe` works on a connector (`"github"`), a method (`"github.list_pull_requests"`), or a snippet name. A snippet wins if its name matches a connector's. Search ranks with executor-style matching: names are normalized (`camelCase`/`snake_case`/dots split into tokens), fields are scored by weight (path 12, method 10, connector 8, description 5) with bonuses for exact, prefix and phrase matches, and results are capped at 50. When `truncated` is true the model should search again with a more specific query.

`codemode.step` is the explicit side-effect boundary that makes [abort-and-replay](#abort-and-replay) correct: the closure runs inside the sandbox, the result is recorded in the log, and on replay the closure is skipped.

```js
const stamp = await codemode.step("now", () => Date.now());
const roll = await codemode.step("roll", () => Math.floor(Math.random() * 6));
```

A step is for what the sandbox itself can do nondeterministically: time and randomness. The sandbox has no `fetch` and no `crypto`, so a call to the outside world goes through a connector instead.

## Executor vs Runtime

|          | Executor                                       | Runtime                                  |
| -------- | ---------------------------------------------- | ---------------------------------------- |
| What     | Code sandbox                                   | Durable execution engine                 |
| Lifetime | One `execute()` call                           | Every session that shares the directory  |
| State    | None                                           | Tool-call log, pending actions, snippets |
| Examples | `QuickJsExecutor` (the `Executor` trait)       | `CodemodeRuntime`                        |

The executor runs code. The runtime wraps the executor and adds durability, approvals, rollback, and state. ptc has no browser sandbox: `QuickJsExecutor` is the one executor.

## Abort and replay

The core mechanism. When the model's code runs, every tool call is recorded in a durable log:

1. **Read** (no annotation) → executes, result recorded in the log.
2. **Approval-required action** → recorded as `pending`, and the run **aborts**.
3. On **continue** → the same code re-runs. Every call already in the log is served from it (a noop replay: reads return their recorded result, applied actions return theirs). The newly approved action executes for real. The run proceeds to the next pause or to completion.

```
run 1:  search() ──exec──> "results"        [logged: applied]
        list_prs() ──exec──> [pr1, pr2]      [logged: applied]
        create_issue() ──PAUSE──             [logged: pending]
        ✗ run aborts

user approves

run 2:  search() ──replay──> "results"       (from log, no re-exec)
        list_prs() ──replay──> [pr1, pr2]     (from log, no re-exec)
        create_issue() ──exec──> { number }   (approved, runs for real)
        post_comment() ──exec──> ok            (continues)
        ✓ run completes
```

The log is the replay spine. Everything (replay, rollback, audit) reads off it.

## Determinism requirement

Replay only works if the code is **deterministic up to tool calls**. The Nth tool call on run 1 must be the Nth tool call on run 2, with the same arguments. If the code branches on `Math.random()` or `Date.now()` in a way that changes which tools it calls, or passes nondeterministic values as arguments to an approval-gated action, replay diverges. The runtime detects this (the connector or method differs, or the stably stringified arguments differ from the recorded call), records the execution as failed, and the tool returns an error result rather than failing the call:

```json
{
  "status": "error",
  "executionId": "exec_...",
  "error": "Codemode replay divergence at step 2: github.create_issue was called with different arguments than the recorded run. Arguments must be deterministic across replays. Wrap nondeterministic inputs in codemode.step(name, fn)."
}
```

In Rust that is `ProxyToolOutput::Error { execution_id, error, .. }`. Over MCP the reply also sets `isError`. Returning the divergence as data keeps the agent loop intact and lets the model self-correct. To make nondeterministic work replay-safe, wrap it in `codemode.step(name, fn)` so the value is captured once and replayed identically.

**ptc is stricter than Code Mode here, on one point.** Code Mode skips the arguments check when either side's arguments are absent. ptc skips it too, except for a call that was recorded as `pending`. A pending call is the one the user approved, so its arguments must match exactly on resume: a call recorded with no arguments can't resume with some, and the reverse. Key order doesn't matter.

In practice, model-generated code is naturally deterministic: it fetches data, branches on the data (which is replayed identically), and calls tools. The constraint only bites if code uses nondeterministic sources to drive control flow or build action arguments.

**Issue tool calls sequentially.** The replay cursor assigns each call its sequence number when the call reaches the host, so `await a(); await b();` is stable across runs but `await Promise.all([a(), b()])` is not: the two calls can arrive in either order. On a run that never pauses this is harmless, but if such a run later pauses and resumes, the reordered calls trip divergence detection. Await connector calls one at a time in any run that might pause for approval.

## Unawaited tool calls

A program can return before a tool call it started has finished, for example `async () => { github.ping(); return 1; }`. When `execute()` settles, the sandbox gets an error for each call still pending: "The code execution finished before this tool call settled. Await every tool call before returning." The host keeps running those calls to completion, so fire-and-forget calls still take effect, but the program never sees their results.

## The tool-call log

Each entry in `ExecutionState.log` is a `ToolLogEntry`:

| Field               | Type             | Meaning                                                                                                      |
| ------------------- | ---------------- | ------------------------------------------------------------------------------------------------------------ |
| `seq`               | `i64`            | Position in the run                                                                                          |
| `connector`         | `String`         | Connector name. A `codemode.step` is logged under `__step`, with the step's name as `method`                |
| `method`            | `String`         | Method name                                                                                                  |
| `args`              | `Option<Value>`  | The call's arguments                                                                                         |
| `result`            | `Option<Value>`  | Recorded for replay (never for ephemeral entries)                                                            |
| `requires_approval` | `bool`           | Whether the call needed approval                                                                             |
| `ephemeral`         | `Option<bool>`   | Replay policy `reexecute`: the call re-runs instead of replaying                                             |
| `state`             | `ToolLogEntryState` | `Executing`, `Applied`, `Pending`, `Reverted` or `Error`                                                  |

A call is logged `Executing` the moment the runtime decides to run it, and only flips to `Applied` once its result is recorded. So a crash between those two points replays as a fresh execution (re-run) rather than replaying a missing result. Once a run pauses or terminates, every further call or step gets a pause decision and records nothing, so model code that catches the pause and keeps going cannot apply extra effects.

The log lives in the runtime's SQLite database, one row per entry, so recording a call appends a row instead of rewriting the whole execution. The tables are `cm_executions`, `cm_log` and `cm_snippets`.

The tool's output echoes the log on every outcome as `calls` (see [Approvals](./approvals.md)), so a host can render the run's audit trail from the tool result. `runtime.executions()` remains the durable source for past runs. `ptc serve --durable` drops `calls` from what it sends to the MCP host, so the log never enters the model's context.

### Ephemeral entries

A tool can opt out of result recording with [`replay: Some(Replay::Reexecute)`](./connectors.md). Its calls are still logged (for sequencing and divergence detection) but the result is never stored: a replay **re-executes** the call instead of replaying a recorded value. Use it for idempotent reads with large results (file contents, directory listings) that would otherwise bloat the durable log.

### Size limits

Any single recorded value (a call's arguments, a recorded result, the final result) is capped at 1,000,000 characters serialized (`MAX_DURABLE_VALUE_BYTES`, counted in UTF-16 code units). Truncating a logged value is never an option, because replay would feed resumed code corrupted data. So an oversized argument or call result **fails the run** with a model-actionable error suggesting the data be written to a file and passed by reference. An oversized **final** result does not fail the run (replay never needs it): the run completes, the model receives the real value, and the audit trail stores a placeholder note.

### Results are JSON

In Code Mode the sandbox hands its result to the host by structured clone. In ptc it travels as JSON. A `Uint8Array` or `ArrayBuffer` the script returns reaches Rust as the envelope object `{"__codemode_binary_v1__": "<kind>", "data": "<base64>"}`, and a BigInt as `{"__codemode_bigint_v1__": "<digits>"}`. The module `ptc::codec` converts envelopes to bytes and back. The text the model sees is what `JSON.stringify` would print for the real value, with a BigInt printed as its digits. One loss: an envelope doesn't record a typed array's element type, so an `Int16Array` shows as its bytes.

## Rollback

Rollback walks the log backward and calls the `revert` of **every** applied action that has one, independent of `requires_approval`. A non-approval write with a `revert` is still undone; an approval-gated action without a `revert` is not. The runtime marks only the entries that actually reverted as `Reverted`:

```rust
use ptc::connectors::base::connector_revert;
use ptc::ConnectorTool;

fn decorate(name: &str, t: ConnectorTool) -> ConnectorTool {
    if name == "create_issue" {
        return ConnectorTool {
            requires_approval: true,
            revert: Some(connector_revert(|_args, result, _ctx| async move {
                let number = result
                    .as_ref()
                    .and_then(|result| result["number"].as_i64())
                    .ok_or("the result has no issue number")?;
                close_issue(number).await // your own function
            })),
            ..t
        };
    }
    t
}
```

Put this in a connector's `tool` hook, as in [Codemode](./index.md). Tools without a `revert` are skipped. Rollback runs a call's `revert` if it has one, so leave `revert` off reads. `reject()` does **not** roll back: it only ends a paused execution (marking it `rejected`). Call `rollback()` to undo actions already applied earlier in the run. Rollback attempts every revert even if one fails, then returns `Err("Rollback reverted N action(s) but M failed: ...")`, and, if at least one revert ran, marks the execution `rolled_back` so the audit trail reflects that its effects were undone.

```rust
use ptc::{CodemodeRejectOptions, CodemodeRollbackOptions, CodemodeRuntimeHandle};

async fn undo(runtime: &dyn CodemodeRuntimeHandle, execution_id: String) -> Result<(), String> {
    runtime
        .reject(CodemodeRejectOptions {
            seq: 1,
            execution_id: execution_id.clone(),
        })
        .await?;
    runtime
        .rollback(CodemodeRollbackOptions { execution_id })
        .await
}
```

A terminal execution is one of `completed`, `error` (a failed sandbox run or a replay divergence), `rejected`, or `rolled_back`. These are exactly the statuses a connector's `dispose_execution` hook fires for. `running` and `paused` are not terminal.

`ptc serve --durable` doesn't offer rollback. Its connectors wrap MCP tools, and an MCP tool has no `revert`, so rollback would do nothing.

## Retention

The execution log is the audit trail, so it grows with every run. Terminal executions (completed or errored) are **auto-pruned** as new runs begin, keeping the newest `max_executions` (default 50, `DEFAULT_MAX_EXECUTIONS`). Running and paused executions are never pruned: an awaiting-approval run is always resumable.

```rust
use ptc::CodemodeRuntimeHandle;

async fn retention(runtime: &dyn CodemodeRuntimeHandle) -> Result<(), String> {
    let runs = runtime.executions(Some(20)).await?; // newest first
    if let Some(run) = runs.first() {
        runtime.delete_execution(&run.id).await?; // returns whether it existed
    }
    runtime.prune_executions(Some(10)).await?; // keep only the newest 10 terminal runs
    Ok(())
}
```

Because paused runs are exempt from pruning, an approval nobody ever answers would otherwise live forever, holding its log and any per-execution connector resources. `runtime.expire_paused(...)` (default 24 hours) marks stale paused runs `rejected` and fires each connector's `dispose_execution`. It also marks a run that was still `running` past the cutoff as `error`, since its host never finished the pass. It returns the expired ids. Call it from a timer of your own:

```rust
use ptc::{CodemodeExpireOptions, CodemodeRuntimeHandle};

async fn expire(runtime: &dyn CodemodeRuntimeHandle) -> Result<Vec<String>, String> {
    runtime
        .expire_paused(Some(CodemodeExpireOptions {
            max_age_ms: Some(24 * 60 * 60 * 1000),
        }))
        .await
}
```

`ptc serve --durable` calls it once, at startup, with the default age. There is no background loop, so a run that pauses during a session stays paused until the next start.

## Shaping results

A run's final result can be large enough to crowd the model's context. Pass `transform_result` to reshape the **model-facing** result of a completed run, most often to truncate it. It runs after the raw result is recorded, so the audit trail (`runtime.executions()`) keeps the full value while the model sees the shaped one. It applies on both the initial run and a resume after approval.

```rust
use std::sync::Arc;

use ptc::truncate::{TruncateOptions, truncate_result};
use ptc::TransformResult;

fn transform() -> TransformResult {
    // Cap response size; small structured results pass through unchanged.
    Arc::new(|result| {
        Box::pin(async move {
            Ok(result.map(|value| {
                let options = TruncateOptions {
                    max_tokens: Some(2000),
                    ..Default::default()
                };
                truncate_result(&value, Some(&options)).into_owned()
            }))
        })
    })
}
```

Pass it as `transform_result: Some(transform())`. `ptc serve --durable` does this for you with the default budget (6,000 tokens, 4 characters each: 24,000 characters). So durable results over the budget reach the model truncated, while the log keeps the full value (up to the size limit above).

`truncate_result(&value, options)` returns the value unchanged when its serialized size is within budget. When it isn't, the value is shrunk structurally, largest values first, so the model still receives valid JSON of the original shape: a clipped string ends with `--- TRUNCATED --- <n> chars`, a clipped array ends with a `--- TRUNCATED --- <n> more items` element, and an object that had to lose entries gains a `"--- TRUNCATED ---"` entry naming the omitted keys. `truncate_response(text, options)` is the string-only variant. Both take `TruncateOptions { max_chars, max_tokens }`.

`CodemodeTool::to_model_output` gives the model everything but `calls`, with `logs` bounded the same way. The durable call log (every connector call's args and result) stays out of the model's context.

`transform_result` shapes only the final returned value. Individual connector results inside the run are unaffected, so the model's own code still sees full data to reason over.

## Snippets

The runtime also stores [snippets](./snippets.md): durable, addressable scripts that `runtime.save_snippet(name, ...)` promotes and the model re-runs with `codemode.run(name)`. They live here because the runtime is the natural home for accumulated state (unlike the executor and connectors, which are transient).

## Runtime identity

The runtime's identity is an explicit **name** (default `"default"`):

```rust
use std::path::Path;
use std::sync::Arc;

use ptc::proxy_tool::FacetHost;
use ptc::{
    CodemodeConnector, CodemodeRuntimeHandle, CreateCodemodeRuntimeOptions, QuickJsExecutor,
    QuickJsExecutorOptions, create_codemode_runtime,
};

fn named(
    dir: &Path,
    connectors: Vec<Arc<dyn CodemodeConnector>>,
) -> Result<Arc<dyn CodemodeRuntimeHandle>, String> {
    create_codemode_runtime(CreateCodemodeRuntimeOptions {
        ctx: Arc::new(FacetHost::directory(dir)),
        executor: Arc::new(QuickJsExecutor::new(QuickJsExecutorOptions::default())),
        connectors,
        name: Some("research".to_string()), // optional: distinct names keep separate histories
        max_executions: None,
        transform_result: None,
    })
}
```

A name may hold letters, digits, `_`, `-` and `.`. Each name has its own file, `codemode-<name>.sqlite`, in the directory. A name that breaks the rule is an error: `Invalid codemode runtime name "a b" — use letters, digits, "_", "-" or "."`.

The connector set is **data, not identity**: adding, removing or renaming a connector does not address a different runtime, so executions and snippets survive connector changes. Staleness is handled with recorded requirements instead. Every execution and snippet records the connector names it ran with, and:

- **Resuming** a paused run whose recorded connectors are no longer configured returns a clear error outcome (instead of diverging confusingly mid-replay).
- **Running a snippet** (`codemode.run`) whose recorded connectors are missing returns an error explaining which connector is absent.

Use distinct names when two runtimes should not share history (for example, two unrelated tools in one host).

The runtime handle keeps the same `ctx`, `executor`, `connectors` and `name` together, so lifecycle calls address the same database:

```rust
use ptc::{CodemodeApproveOptions, CodemodeRollbackOptions, CodemodeRuntimeHandle};

async fn lifecycle(runtime: &dyn CodemodeRuntimeHandle, execution_id: String) -> Result<(), String> {
    let waiting = runtime.pending(None).await?;
    println!("{} action(s) waiting", waiting.len());
    runtime
        .approve(CodemodeApproveOptions {
            execution_id: execution_id.clone(),
        })
        .await?;
    runtime
        .rollback(CodemodeRollbackOptions { execution_id })
        .await
}
```

## Why a SQLite file

Code Mode's runtime is a Durable Object facet of the agent. ptc has no Durable Objects, so the runtime is a SQLite file in a directory, for the same reasons:

- The log, snippets and state must survive a restart, because approvals can take minutes or hours.
- The database is durable; the executor and connector connections are transient and re-provided each time ptc starts.
- One named runtime owns the whole execution lifecycle, with its own isolated database.

**The file is sensitive.** It holds every script, its tool arguments and its results in plain text. `ptc serve --durable` creates its directory readable by its owner only, and refuses to start on a directory that group or others can open. Anyone who can write to the database can change what a resumed run replays, and every ptc on the same directory sees the same paused runs. Keep the directory private.
