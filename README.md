# Programmatic Tool Calling in Rust

A program that lets a model call tools by writing code, inspired by
Cloudflare's Code Mode, as a command-line tool and MCP server. `ptc serve`
gives an AI agent one `code` tool: the model writes JavaScript that calls the
tools of the MCP servers you configure, chains them, filters the results and
returns only what it needs, so it can answer
questions like `which of my open pull requests have failing checks?` or
`which files in my project mention the old API name?`. The script
runs in QuickJS with no network, files or environment of its own: the only
thing it can reach is the tools of the MCP servers in your config (which can
themselves reach files and the network). See [SECURITY.md](SECURITY.md) for
what is and isn't protected.

**Set it up with an agent.** Paste this into Claude Code, Codex or Cursor:

```
Download and set up the Programmatic Tool Calling in Rust (ptc) CLI and its MCP server by following https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust/blob/main/SETUP.md
```

**Update it with an agent.** Paste this to get the newest version:

```
Update the Programmatic Tool Calling in Rust (ptc) CLI and its MCP server to the newest version by following https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust/blob/main/UPDATE.md
```

Or run `ptc update` to see what's new and `ptc update --apply` to install
it. ptc has no `update` tool for agents: the agent runs these in a terminal.

## Use at your own risk

This tool is provided **as is, without warranty of any kind**.
By using it you accept that:

- **Scripts the model writes call your real tools, with your credentials.**
  Anything a connected server can do, a script can do. Connect only servers
  and tools you are willing to hand to a model.
- You are responsible for following the terms and policies of every server
  you connect and every service behind it.
- An approval is only as strong as your agent's permission prompt on the
  `approve` tool. If your agent auto-approves tool calls, nothing stops a
  run that you meant to gate.
- **You use it entirely at your own risk.** The author takes no
  responsibility for how it is used, or for any consequence of using it,
  including action taken by a service or any other party.

## Requirements

- macOS or Linux
- [`rust`](https://www.rust-lang.org/tools/install) (the repository pins its
  toolchain in `rust-toolchain.toml`, and `rustup` fetches it)
- `git`
- Node, optional (only for MCP servers started with `npx`)

## To install

Clone this repository

```bash
git clone https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust && cd ./Programmatic-Tool-Calling-in-Rust
```

Build and install `ptc` to `~/.cargo/bin`

```bash
make install
```

List the MCP servers ptc should wrap in `~/.ptc/config.toml`, one
`[servers.<name>]` table each. It can hold tokens, so keep it private

```toml
[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "<token>" }
requires_approval = ["create_issue", "merge_pull_request"]

[servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]
```

A `command` server inherits ptc's environment as well as its `env`. A `url`
server that needs a browser sign-in (OAuth) is signed in with
`ptc auth login <server>`. See [docs/connectors.md](docs/connectors.md).

Connect an agent (prints the exact command or config for your client)

```bash
ptc mcp install --client claude
```

Optionally, register durable mode instead, for approvals, a SQLite log and
saved snippets

```bash
ptc mcp install --client claude --durable
```

## Commands

`mcp install` only prints: it never writes a client's config or runs the
client.

- `serve [--config PATH] [--timeout MS]`: serve the `code` tool over stdio,
  for your agent to start. The config comes from `--config`, else
  `$PTC_CONFIG`, else `~/.ptc/config.toml`. `--timeout` caps one `code` call
  (60000 ms by default). Plain mode has one tool, `code`.
- `serve --durable [--db-dir PATH]`: run scripts on the durable runtime.
  Each server becomes a global (`github.create_issue({...})`), every run and
  tool call is recorded in SQLite (`~/.ptc/runtime` by default), and
  `codemode.search` and `codemode.describe` find tools. The agent sees five
  tools: `code`, `approve`, `reject`, `pending` and `save_snippet`.
- `mcp install --client claude|codex|cursor [--durable]`: print the command
  or config that registers ptc with a client.
- `auth login <server> [--no-browser]`: sign in to one `url` server in your
  browser. `--no-browser` prints the address instead of opening it. The
  `auth` commands take `--config PATH` too.
- `auth status [--json]`: show which `url` servers are signed in, need a
  sign-in or use `headers`. It makes no network calls and prints no token.
- `auth logout <server>`: delete that server's stored sign-in. This removes
  the local file only; it does not revoke the token at the server.
- `update [--apply] [--json]`: check for a newer version, and with `--apply`
  pull `main` and reinstall (this builds and runs the code on `main`: see
  [SECURITY.md](SECURITY.md)). `--json` prints the report as JSON (not with
  `--apply`).
- `--version`: print the version, commit and date of the build.
- `--help`: see every option.

## How it works

Like Code Mode, ptc replaces a long list of tool definitions with one `code`
tool. The model writes a short script instead of making a call per step, so
filtering, joining and looping happen in code, and only the final result
comes back to the model. See [docs/index.md](docs/index.md).

In plain mode every tool of every configured server is a method on
`codemode`, named `<server>_<tool>`. Tools listed in `requires_approval` are
left out, so scripts cannot see or call them. In durable mode a script that
calls a listed tool pauses, the agent shows you the action, and the run
continues only after `approve`. See [docs/approvals.md](docs/approvals.md).
Scripts run in a fresh QuickJS runtime with no network, files or
environment of their own: see [docs/runtime.md](docs/runtime.md) and
[SECURITY.md](SECURITY.md). Runs that worked can be
saved and reused by name: see [docs/snippets.md](docs/snippets.md).

ptc is also a Rust library that mirrors Code Mode's API, for building your
own host and writing your own connectors: see
[docs/connectors.md](docs/connectors.md).

## Cargo features

For the library. The `ptc` binary is built with the defaults.

- `preserve-order` (on by default): JSON objects keep their insertion order,
  like a JavaScript object, by turning on serde_json's `preserve_order`. Use
  `default-features = false` to leave it off; object keys then come out
  sorted, and nothing else changes.

## Notes

- **Provided as is.** MCP servers and the services behind them can change
  without notice, and parts of this tool may stop working. There is no
  warranty: see `LICENSE`.
- Not affiliated with or endorsed by Cloudflare.
- To report a security problem, see [SECURITY.md](SECURITY.md).
- Inspired by Cloudflare's Code Mode (`@cloudflare/codemode` 0.5.9). Where
  ptc differs is listed in `docs/`. See `NOTICE`.
- MIT. See `LICENSE` and `NOTICE`.
