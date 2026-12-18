# Changelog

## Unreleased

Two Rust-side additions to the library (not Code Mode behaviour). Defaults are
unchanged for ptc's own users.

- **`QuickJsExecutorOptions::memory_limit`:** the QuickJS heap limit in bytes.
  `None` keeps the 128 MiB default. A script over the limit fails with an
  out-of-memory error. The new public field breaks a struct literal that
  names every field; `..Default::default()` keeps working.
- **`preserve-order` feature (on by default):** turns on serde_json's
  `preserve_order`, so JSON objects keep their insertion order like a
  JavaScript object. A dependent can use `default-features = false` to leave
  it off: object keys then come out sorted (generated types, `describe` and
  `search` output, objects handed to scripts) and nothing is lost. Replay
  comparison of recorded call arguments sorts keys itself and is unaffected.

## 0.3.0

The first public release.

ptc is a program that lets a model call tools by writing code, inspired by
Cloudflare's Code Mode. `ptc serve` is an MCP server over stdio for Claude
Code, Codex and Cursor. It wraps the MCP servers in your config and gives the
agent one `code` tool: the model writes JavaScript that calls those tools,
chains them and returns only what it needs. Scripts run in QuickJS with no
network, files or environment of their own.

- **`ptc serve`:** plain mode has one `code` tool. Tools listed in
  `requires_approval` are left out, so scripts can't call them.
- **`ptc serve --durable`:** adds approvals, a SQLite log of every run and
  saved snippets. A script that calls a listed tool pauses until the `approve`
  tool resumes it, and `approve` must repeat the pending action exactly.
- **`ptc auth login`, `status` and `logout`:** browser sign-in (OAuth) for
  `url` servers. Tokens are kept in private files beside the config, are
  renewed automatically, and are never printed. `logout` deletes the local
  file but does not revoke the token at the server.
- **`ptc update`:** shows what is new on `main`; `--apply` pulls it and runs
  `make install`.
- **`ptc mcp install`:** prints the command or config that registers ptc with
  Claude Code, Codex or Cursor. It never writes a client's config.
- **A Rust library** that mirrors Code Mode's API, for building your own host
  and connectors.

Security hardening in this release (see [SECURITY.md](SECURITY.md)):

- Errors and logs show only a server's origin, never the path or query of its
  URL, which can hold an API key.
- A server's stderr is passed through with control characters and URL paths
  removed, and each line is capped.
- ptc warns when a `url` server uses plain `http://` away from this machine,
  and only opens `http://` sign-in addresses on this machine.
- The sign-in listener ignores callbacks with the wrong host or state.
- ptc warns when the config file is readable by group or others.
- `ptc update --apply` builds only a folder that is the ptc source, checks it
  again after the pull, and prints the commit it is building.
