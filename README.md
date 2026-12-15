# ptc

Programmatic tool calling for Claude Code and Codex, in one Rust binary.

Instead of the model calling tools one at a time, with every intermediate result passing through its context, it writes a short JavaScript program that calls your MCP tools and command-line programs, loops, filters, and returns only what it needs. ptc runs the program in an embedded QuickJS engine. It's like Cloudflare's [Code Mode](https://github.com/cloudflare/agents/tree/main/packages/codemode), as a local MCP server.

```js
const issues = await github.list_issues({ owner: "acme", repo: "api", state: "open" });
const stale = issues.filter(i => Date.now() - Date.parse(i.updated_at) > 30 * 864e5);
const log = await cli.git(["log", "--oneline", "-20"]);
return { stale: stale.map(i => i.number), recentCommits: log.stdout.split("\n").length };
```

## Install

```sh
cargo install --path .        # installs ptc into ~/.cargo/bin
ptc import                    # copy your MCP servers from Claude Code and Codex
claude mcp add --scope user ptc -- ptc serve
```

For Codex, add this to `~/.codex/config.toml`:

```toml
[mcp_servers.ptc]
command = "ptc"
args = ["serve"]
```

`ptc setup` prints these steps with full paths. It runs on macOS and Linux.

## What the model gets

| Tool | Purpose |
|---|---|
| `search` | Find tools across all connected MCP servers (`""` lists namespaces) |
| `describe` | TypeScript signatures for `namespace.tool` or a whole namespace |
| `execute` | Run a script; returns its result, `console.log` output and call count |
| `save_script` / `list_scripts` / `run_script` / `delete_script` | Keep and reuse scripts that work |

Inside a script:

- `await <server>.<tool>({...})` calls an MCP tool. JSON replies come back parsed, and error replies throw.
- `await cli.<program>([args], { cwd, env, stdin, timeoutMs })` runs any program on PATH, and `await cli.sh("a | b")` runs a shell line. Both return `{ code, ok, stdout, stderr }`.
- `await scripts.<name>(args)` calls a saved script. The script's own input is `args`.
- `sleep(ms)`, `setTimeout` and `console.*` are available. There is no `fetch`, `require` or file access except through tools and `cli`.

## Config

`~/.ptc/config.toml` (or `--config`, or `$PTC_CONFIG`):

```toml
[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "..." }

[servers.linear]
url = "https://mcp.linear.app/mcp"
headers = { Authorization = "Bearer ..." }

[cli]
timeout_ms = 120000
max_output_bytes = 1048576
```

Saved scripts live in `~/.ptc/scripts/`.

## Trust

There is no sandbox. Scripts can run any program on your PATH as you, and calls made through ptc don't go through Claude Code's or Codex's per-command approval prompts. The JavaScript engine itself has no file, network or process access, so a script can only act through the MCP tools and `cli` calls described above. Each run has a time limit and a 512 MB memory cap.

## Commands

`ptc serve` · `ptc exec <file|->` · `ptc run <name>` · `ptc search [query]` · `ptc describe <names>` · `ptc scripts` · `ptc import` · `ptc setup`

Set `PTC_DEBUG=1` to see MCP servers' stderr, and `PTC_LOG=debug` for ptc's own logs.
