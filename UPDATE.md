# Updating ptc (for agents)

You are updating an installed **ptc** (the `ptc` binary) to the newest
version. Follow these steps in order. Run each command, check its result,
and stop with a clear message to the user if a step fails.

Updating builds and runs the code on the repository's `main` branch (`git
pull`, then `make install`), so only do it for a repository the user trusts.
ptc checks that the folder is the ptc source before and after the pull, and
prints `building commit <sha> from <remote>`; if the remote is not the one you
expect, stop and tell the user.

The user's `~/.ptc/config.toml` and the durable runtime's database are kept:
updating replaces only the `ptc` program.

## Quick path

The built-in updater does every step below:

```bash
~/.cargo/bin/ptc update --apply
```

If it ends with `Updated. Restart ptc in your agent (reconnect the ptc MCP
server) to load it.`, or `ptc update` alone prints `Up to date.`, skip to
step 5. If it fails, read its message (it never discards local changes) and
follow the steps below. It does not accept `--json`: `--apply prints
progress, not JSON; run it without --json`.

## 1. Find the code

```bash
~/.cargo/bin/ptc update --json
```

The `source_dir` in its `status` is the clone this build came from. Check
its remote:

```bash
cd ~/Programmatic-Tool-Calling-in-Rust && git remote get-url origin
```

This should print the ptc repository, as
`https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust` or
`git@github.com:Al3xWalton/Programmatic-Tool-Calling-in-Rust` (with or
without `.git`). If `~/Programmatic-Tool-Calling-in-Rust` does not exist,
use the `source_dir` from `ptc update --json` instead. If the user never
installed it, follow
https://github.com/Al3xWalton/Programmatic-Tool-Calling-in-Rust/blob/main/SETUP.md
instead and stop here.

If `ptc update` says `could not check for updates: this clone has no 'origin'
remote yet`, or `the source folder <dir> is gone`, the build did not come
from a clone of the repository: follow SETUP.md step 3 and step 4 to clone and
install it.

## 2. Check for a new version

```bash
~/.cargo/bin/ptc update
```

It prints `Installed  <version> (<commit> <date>)`, then one of:

- `Up to date.`: tell the user ptc is already up to date and stop.
- `<N> newer change(s) on GitHub:`, with the changes listed (the newest 30):
  show the user the list, since it is what changed.
- `Nothing new on GitHub, but this build differs from main: --apply
  reinstalls it.`: an earlier install did not finish, or the build had
  uncommitted changes. Skip to step 4.

A `Note:` line after that is a caveat, such as a build that is ahead of
`main`. Pass it on to the user.

## 3. Get the new code

```bash
cd ~/Programmatic-Tool-Calling-in-Rust && git pull --ff-only origin main
```

`ptc update --apply` refuses, and changes nothing, in these cases:

- `<dir> has uncommitted changes; commit or stash them first`: tell the user
  and stop. Do not discard their changes.
- `<dir> is not the ptc source ...`: the folder's `Cargo.toml` doesn't name the
  `ptc` package, so nothing was built. Tell the user and stop.
- `<dir> is on <branch>, not main; switch it to main first`, or `<dir> is on
  a detached HEAD, not main; switch it to main first`: ask the user before
  running `git switch main`.

If `git pull --ff-only` fails because the histories have diverged, tell the
user and stop.

## 4. Build and install

```bash
make install
```

This rebuilds `ptc` into `~/.cargo/bin`. It takes a few minutes. If
`ptc update --apply` reported `` `make install` failed; the code was updated,
but the new build may not be installed ``, run `make install` here and read
its error.

Check it:

```bash
~/.cargo/bin/ptc --version
```

The commit in `--version` should match `git rev-parse --short=7 HEAD` in the
clone.

## 5. Reload the MCP server

The running `ptc` MCP server is still the old version. Tell the user to
restart or reconnect their client (in Claude Code: `/mcp`, then reconnect
`ptc`). Once reconnected, call the `code` tool with `async () => 1 + 1`: it
should return `2` (in `--durable` mode, a JSON object whose `result` is `2`).

Tell the user the update is done, and summarise the changes from step 2.
