# Setting up ptc (for agents)

You are installing **ptc**, a program that lets a model call tools by writing
code, inspired by Cloudflare's Code Mode, and connecting its MCP server
(`ptc serve`) to yourself. Follow these steps in order. Run each command,
check its result, and stop with a clear message to the user if a step fails.
Do not skip the checks.

The user must do three things themselves: accept the terms in step 0, decide
in step 5 which MCP servers ptc wraps and which of their tools need approval,
and sign in to any `url` server that needs a browser sign-in in step 7.
Everything else you can do.

## 0. Show the user the terms, and get their agreement

Before installing anything, show the user this, word for word:

> ptc is provided as is, without warranty. Scripts the
> model writes call your real tools, with your credentials. You are
> responsible for following the terms and policies of every server you
> connect. An approval is only as strong as your agent's permission prompt on
> the `approve` tool. You use it entirely at your own risk; the author takes
> no responsibility for how it is used. Do you accept these terms?

Continue only if the user clearly says yes. If they do not, stop and do not
install anything.

## 1. Check the platform

```bash
uname -s
```

This must print `Darwin` (macOS) or `Linux`. On anything else, tell the user
that only macOS and Linux are supported and stop.

## 2. Check the requirements

```bash
cargo --version && git --version && make --version | head -1 && echo ok
```

- If `cargo` is missing, ask the user before installing Rust. Then run
  `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y`
  followed by `. "$HOME/.cargo/env"`.
- If `git` or `make` is missing, ask the user to install it and wait.
- Node is needed only if the user's MCP servers start with `npx`. Check it
  when you get to step 5.

## 3. Get the code

```bash
git clone https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust ~/Programmatic-Tool-Calling-in-Rust && cd ~/Programmatic-Tool-Calling-in-Rust
```

If `~/Programmatic-Tool-Calling-in-Rust` already exists, run
`cd ~/Programmatic-Tool-Calling-in-Rust && git pull --ff-only` instead.

## 4. Build and install

```bash
make install
```

This builds `ptc` into `~/.cargo/bin`. The repository pins its Rust toolchain
in `rust-toolchain.toml`, so the first build also downloads it. It takes a
few minutes.

Check that it worked:

```bash
~/.cargo/bin/ptc --version
```

## 5. Configure the MCP servers (the user decides)

ptc reads `~/.ptc/config.toml` (or the file named by `$PTC_CONFIG`). It has
no account of its own. A `command` server brings its credentials in `env`. A
`url` server takes them in `headers`, or signs in through the browser (step 7).

If the file exists, show it to the user (hide the values of `env` and
`headers`, and never print a token) and ask before changing anything.
Otherwise ask the user:

1. Which MCP servers should ptc wrap? For each, you need either a `command`
   (with its `args`, `env` and `cwd`) or a `url` (with `headers`). Scripts
   use the server's name to call it, so ptc turns it into a JavaScript
   identifier: `aws-mcp` becomes `aws_mcp` (ptc says so on stderr). Prefer
   plain names.
2. Which of their tools must wait for approval, such as tools that create,
   send or delete things? List each tool's name as the server lists it, in
   `requires_approval`. Approvals pause a run only in durable mode (step 6).
   In plain mode, a listed tool is left out, so scripts cannot call it.

Then write the file with owner-only access, because it can hold tokens:

```bash
mkdir -p ~/.ptc && touch ~/.ptc/config.toml && chmod 600 ~/.ptc/config.toml
```

Put one table per server in it, for example:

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

Set exactly one of `command` and `url` for each server, or `disabled = true`
to keep an entry switched off. ptc only reads this file; it never writes it.
A `command` server inherits ptc's whole environment as well as the `env` in
its entry, so tell the user that if their shell holds secrets. ptc warns on
stderr if the file is open to group or others.

## 6. Connect the MCP server to yourself

Ask the user whether they want plain mode, which has one `code` tool, or
durable mode (`--durable`), which adds approvals, a SQLite log of every run
and saved snippets, and shows five tools: `code`, `approve`, `reject`,
`pending` and `save_snippet`. If they listed anything in `requires_approval`,
recommend durable mode. Pick the line for the client you are running in, and
add `--durable` if they chose it:

```bash
~/.cargo/bin/ptc mcp install --client claude   # Claude Code
~/.cargo/bin/ptc mcp install --client codex    # OpenAI Codex CLI
~/.cargo/bin/ptc mcp install --client cursor   # Cursor, or any client using mcpServers JSON
```

It only prints: it writes nothing and runs no client. For Claude Code, run
the `claude mcp add ...` line it prints. For the others, add the printed
snippet to the named config file (`~/.codex/config.toml` or
`~/.cursor/mcp.json`). For Codex it also prints `[mcp_servers.ptc.tools.*]` tables that pre-approve ptc's tools, so they run even under `approval_policy = "never"` or `codex exec`; `approve` is set to `prompt`, so it always asks the human. If it prints a warning that this is a build-folder
binary, you ran a binary from `target/`: use `~/.cargo/bin/ptc`. Then tell
the user to restart or reconnect the client so the `ptc` server loads.

In durable mode, tell the user that the `approve` tool is the check on what
runs: their client's permission prompt must stay on for it, and they should
read what it shows before they allow it.

## 7. Sign in to servers that need it (the user does this)

```bash
~/.cargo/bin/ptc auth status
```

This lists each `url` server as signed in, `needs_sign_in` or using `headers`.
It makes no network calls and prints no token. If a server needs a sign-in,
ask the user to run this in their own terminal, once per server, because it
opens their browser:

```bash
~/.cargo/bin/ptc auth login <server>
```

`ptc auth logout <server>` deletes the stored sign-in but does not revoke it
at the server.

**Do not run `ptc auth login` for them.** If their machine has no browser,
they can add `--no-browser` and open the address it prints. Then run
`ptc auth status` again to check, and reconnect the client so `ptc serve`
picks the sign-in up. Skip this step if no server needs it.

## 8. Verify

Once reconnected, call the `code` tool with a tiny script:

```js
async () => 1 + 1
```

It should return `2`. If the user configured servers, read the `code` tool's
description: in plain mode it lists every reachable tool as
`codemode.<server>_<tool>`, with its types. Then call one harmless read-only
tool from a script, for example:

```js
async () => await codemode.github_list_pull_requests({ owner: "o", repo: "r" })
```

(Use a real tool name from the description.) In durable mode the description
does not list the tools: call `codemode.search` with a word from a tool name,
and call the tool as `<server>.<tool>(...)`.

Tell the user setup is done and suggest a first question, such as *"Using
ptc, list my open pull requests and tell me which are waiting on review."*

## Updating later

To update to the newest version, follow
https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust/blob/main/UPDATE.md,
or run `~/.cargo/bin/ptc update --apply` in a terminal. That builds and runs
the code on the repository's `main`.

## If something fails later

- `ptc: server "<name>" skipped: ...`: that server's entry in
  `~/.ptc/config.toml` is wrong, and ptc left it out. The message says what
  to fix: a name that cannot be made into a JavaScript identifier (or two names that
  become the same one), both `command` and
  `url` (or neither), an empty `requires_approval` entry, or a key that looks
  like a misspelt `requires_approval` (such as `require_approval`). Fix the
  file, then reconnect.
- ``ptc: server "<name>" left out: needs a sign-in: run `ptc auth login
  <name>` ``: that `url` server wants a browser sign-in. Ask the user to run
  that command (step 7), then reconnect.
- ``ptc: server "<name>" left out: its sign-in has expired or was revoked: run
  `ptc auth login <name>` ``: the stored sign-in no longer works. The user
  signs in again with that command, then reconnects.
- `ptc: server "<name>" left out: ...`: ptc could not use that server. The
  rest of the message says why, for example that its connection closed (its
  command failed or a path does not exist), listing its tools failed, or
  `requires_approval names <tool>, which the server doesn't list; check the
  spelling`. Run the server's own command in a terminal to see its real
  error.
- `ptc: <file> is not valid TOML: ... (line N)`, or `has a wrong type in
  [servers] (line N)`: fix that line. `args` and `requires_approval` must be
  lists of strings, and `env` and `headers` must be tables of strings.
- `ptc: no MCP servers connected; the code tool has no upstream tools`:
  nothing in the config connected. Check that the file exists and that its
  servers are not `disabled`.
- ``ptc: <dir> is accessible to other users (mode NNN); run `chmod 700 "<dir>"`
  or pass another --db-dir``: durable mode keeps tool arguments and results in
  that folder, so ptc refuses to start until only the user can open it. Run
  the `chmod` it prints, then reconnect.
- `ptc: could not check for updates: this clone has no 'origin' remote yet`:
  the source folder is not a clone of the GitHub repository. Follow step 3
  to clone it, then step 4.
