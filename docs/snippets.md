# Snippets

_Adapted from Code Mode's docs/codemode/snippets.md (@cloudflare/codemode 0.5.9, MIT). Where ptc differs, this page says so._

A **snippet** is a saved sandbox script: a reusable pattern that already ran and worked. Snippets are durable: they live in the [Runtime](./runtime.md)'s SQLite file, are addressable by name, and accumulate over time.

Connectors provide raw capability. Snippets are recipes that worked. The split is deliberate: **the model writes and reuses scripts; a person decides which ones are worth keeping.** Promotion is a curation decision. Wire it to a "save this script" button, an eval or your own checks, not to the model's judgement.

Snippets need the durable runtime. Plain `ptc serve` has none, so it has no `codemode.run` and no `save_snippet` tool.

## Lifecycle

```js
// 1. The model writes and runs a script (one execution)
async () => {
  return await github.list_pull_requests({
    owner: "cloudflare",
    repo: "agents",
    state: "open"
  });
};
```

Then a person promotes the run. In Rust, that is `save_snippet`:

```rust
use ptc::{CodemodeRuntimeHandle, SaveSnippetOptions};

async fn promote(runtime: &dyn CodemodeRuntimeHandle) -> Result<(), String> {
    let runs = runtime.executions(Some(1)).await?; // newest first
    let snippet = runtime
        .save_snippet(
            "list-open-prs",
            SaveSnippetOptions {
                description: Some("List open pull requests for a repository.".to_string()),
                input_schema: None,
                execution_id: runs[0].id.clone(),
            },
        )
        .await?;
    println!("saved {}", snippet.name);
    Ok(())
}
```

Or, with `ptc serve --durable`, call the `save_snippet` tool. The host's permission prompt is the check on it:

```json
{
  "name": "list-open-prs",
  "executionId": "exec_...",
  "description": "List open pull requests for a repository."
}
```

```js
// 2. The model finds it via codemode.search and runs it by name
async () => {
  return await codemode.run("list-open-prs");
};
```

`runtime.save_snippet(name, options)` snapshots **an execution's code**. `execution_id` is required. (Code Mode's docs say it defaults to the current execution, but its code requires it too.) The `save_snippet` tool takes `name` and `executionId` (both required), plus `description` and `inputSchema` (a JSON Schema object). A missing run gives the error `No execution "<id>" to save from`. `runtime.snippets()` lists what's saved, sorted by name, and `runtime.delete_snippet(name)` removes it.

**The `save_snippet` tool won't replace a name.** Saving to a name that exists is refused with `A snippet named "<name>" already exists, and snippets are not replaced. Pick another name.` The guard is ptc's, and the library's `save_snippet` still replaces, as Code Mode's does. The reason: a run paused inside `codemode.run("s")` could otherwise have `s` swapped for different code before it is approved, and the new code's later calls would run unreviewed. To change a snippet over MCP, save it under a new name.

## Parameterised snippets

`codemode.run(name, input)` passes `input` to the snippet. If a snippet takes input, write it to accept an argument:

```js
// saved as "list-open-prs"
async (input) => {
  return await github.list_pull_requests({
    owner: input.owner,
    repo: input.repo,
    state: "open"
  });
};

```

Run it from another script:

```js
async () => {
  return await codemode.run("list-open-prs", {
    owner: "cloudflare",
    repo: "agents"
  });
};
```

Snippets with no input are written `async () => { ... }` and run with `codemode.run("name")`. Input travels as JSON. If the call passes none, the snippet's `input` is `undefined`.

The saved code is the execution's code as the model wrote it. ptc normalizes it into one async function before running it, so a snippet can use `codemode.step` and the connector globals. Its calls continue the log of the run that called it. So a gated call inside a snippet pauses the calling run, and the user approves it as they would any other.

Two mistakes come back as a value, not as a thrown error: a name that isn't saved returns `{ error: "Snippet \"nope\" not found." }`, and so does a snippet whose connectors are missing (see below). Check for `error` in the result if a script might call either.

## Discovery

Once saved, snippets surface to the model alongside connector methods:

```js
codemode.search("open pull requests"); // returns methods AND snippets (kind: "snippet")
codemode.describe("list-open-prs"); // returns the snippet's description and source
```

`describe` returns `{ path, description, types, kind: "snippet" }`. Its `types` field holds the description, then the source in a `ts` code fence. If a snippet and a connector share a name, `describe` returns the snippet.

## API

| Call                                                               | Who       | Effect                                                                |
| ------------------------------------------------------------------ | --------- | --------------------------------------------------------------------- |
| `runtime.save_snippet(name, SaveSnippetOptions { .. })`            | Developer | Promote an execution's script to `name`. Returns the `Snippet`.       |
| `save_snippet` tool (`name`, `executionId`, `description?`, `inputSchema?`) | Host | The same over MCP, except that it refuses an existing name.       |
| `runtime.snippets()` / `runtime.delete_snippet(name)`              | Developer | List / remove saved snippets. The MCP host has no delete.             |
| `codemode.run(name, input?)`                                       | Model     | Run a saved snippet, optionally with input.                           |

```rust
use ptc::CodemodeRuntimeHandle;

async fn manage(runtime: &dyn CodemodeRuntimeHandle) -> Result<(), String> {
    for snippet in runtime.snippets().await? {
        println!("{}: {}", snippet.name, snippet.description);
    }
    runtime.delete_snippet("list-open-prs").await?; // returns whether it existed
    Ok(())
}
```

A `Snippet` has these fields. As JSON they use camelCase:

| Field          | Type                | Meaning                                                   |
| -------------- | ------------------- | --------------------------------------------------------- |
| `name`         | `String`            | Unique name; shows in `codemode.search`, addresses `run`  |
| `description`  | `String`            | Short description for search. Empty if none was given     |
| `code`         | `String`            | The saved script source                                   |
| `saved_at`     | `i64`               | Epoch milliseconds                                        |
| `input_schema` | `Option<Value>`     | JSON Schema for the input                                 |
| `connectors`   | `Option<Vec<String>>` | Connector names the source execution ran with           |

## Snippets record their connector requirements

A snippet's code references connectors as globals (`github.list_pull_requests(...)`), so it is only valid when those connectors are configured. When an execution is promoted, the connector names it ran with carry over to the snippet. `codemode.run(name)` checks them against the runtime's current connector set and returns a clear error, naming the missing connector, instead of failing partway through the script: `Snippet "<name>" requires connector(s) "github" that are not configured on this runtime.`

For `ptc serve --durable`, a connector is a server in your config. Remove or rename `github` and the snippets that used it are refused up front. Put it back and they work again.

This means the runtime can gain or lose connectors without orphaning its snippets (see [Runtime identity](./runtime.md#runtime-identity)): snippets whose requirements are still met keep working, and ones whose requirements are not are refused up front.

## Why durable and curated, not authored

- **Grown, not authored:** snippets come from real runs that worked, instead of a human pre-writing recipes.
- **Curated, not self-promoted:** a person decides what the model gets to reuse; the model doesn't grade its own work. Over MCP, the host's permission prompt on `save_snippet` is that decision. If you allow-list the tool, the model promotes its own scripts.
- **Durable:** they persist in the SQLite file across runs and sessions.
- **Self-consistent:** they record the connector set that can run them, and refuse to run without it.

There is no separate skill-source interface to implement. Snippets are part of the runtime.
