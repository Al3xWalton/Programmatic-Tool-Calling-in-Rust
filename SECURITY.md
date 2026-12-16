# Security

ptc runs JavaScript that a model writes, on your machine, with your
permissions and your credentials. This page says what is protected and what
is not, so you can decide what to connect.

## The trust model

- You trust your coding agent. ptc is a tool it uses.
- You trust the MCP servers in your config. ptc passes their replies to the
  script.
- The model's code is not trusted to be correct, so ptc bounds its time,
  memory and output. It is not treated as an attacker, and the sandbox is
  not built to withstand one.

## What a script can and can't reach

A script can call the tools of the MCP servers you wrapped, through
`codemode` (or, in `--durable` mode, one global per server), and use plain
JavaScript with `console`, `setTimeout`, `btoa` and `atob`.

It has no files, sockets, network, environment variables or processes, and
cannot import anything. So a script can do what your wrapped tools can do,
and no more. Those tools may themselves reach files and the network, so
that is the part to size carefully.

A script can also see some internal bindings (`__dispatchers`,
`__connectors`, `__logs`). They lead only to the same wrapped tools, which
are gated the same way. A script can forge the contents of its own run log;
no tool runs, but the log then claims one did.

## What the sandbox is not

- QuickJS is a language sandbox, not a hardened isolate like the ones
  Cloudflare Workers use. A bug in QuickJS could let hostile code out.
- There is no OS-level sandbox (no seccomp, containers or `sandbox-exec`).
  ptc has the permissions of the user who starts it.
- Limits: a time limit (60 s by default, `--timeout`), a 128 MB memory cap,
  a cap on result size, and a fresh QuickJS runtime for every run.

## Approvals (`--durable`)

List tools in `requires_approval` to gate them. In plain `ptc serve` they
are left out, so scripts can't call them. With `--durable`, a script that
calls one pauses, and only the `approve` tool resumes it, after you see the
exact action in your agent's permission prompt.

Limits:

- The only check is that prompt. If you allow `approve` without asking
  (for example `mcp__ptc__*`), or your agent runs without prompts, the model
  can approve its own calls.
- Tools you did not list run without asking, including tools a server adds
  later. After an approval, the rest of the script runs, and its calls to
  unlisted tools are shown to no one first.
- A misspelt entry fails closed: that server is left out.
- The runtime database (`~/.ptc/runtime`, or `--db-dir`) holds every script,
  its tool arguments and its results in plain text. ptc refuses a folder
  that other users can open. Anyone who can write to it can change what a
  resumed run replays.

## Secrets

- **The config** (`~/.ptc/config.toml`) can hold tokens in `env` and
  `headers`. Keep it mode 0600. ptc warns once on stderr if group or others
  can open it; it does not change the file.
- **Sign-in tokens** from `ptc auth login` are stored in plain text, one
  file per server, in an `auth/` folder beside the config (mode 0700, files
  0600). ptc refuses a folder that others can open, and a file that is a
  symbolic link. Any process running as you can read them; scripts can't.
- `ptc auth logout <server>` deletes the local file. It does not revoke the
  token at the server: do that in the service's own settings.
- ptc never prints a token, authorization code or client secret. `ptc auth
  status` makes no network calls and shows each server's origin only, never
  a path or query. With `--no-browser`, `ptc auth login` does print the
  sign-in address, which includes the server's full URL.
- A script's result goes back into the model's context. A script that
  returns a token puts it there.
- Stdio servers inherit ptc's whole environment, plus the `env` in the
  config. Anything in the environment of the process that starts ptc is
  visible to them.
- A server's stderr is passed through to your agent's logs, with control
  characters and URL paths removed and each line capped.
- A `url` server on `http://` away from this machine sends its headers and
  tokens unencrypted. ptc warns on stderr. Use `https://`.

## Updating

`ptc update --apply` runs `git pull --ff-only origin main` in the clone ptc
was built from, then `make install`: it builds and runs whatever is on that
repository's main branch. It checks that the folder is the ptc source
before and after the pull, refuses uncommitted changes, and prints the
commit it is building. Only apply updates if you trust the remote.

## Reporting a vulnerability

Please use GitHub's private vulnerability reporting: open the repository's
**Security** tab and choose **Report a vulnerability**. Don't open a public
issue for a security problem.

## Supported versions

Only the latest release.
