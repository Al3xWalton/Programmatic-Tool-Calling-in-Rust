//! `ptc mcp install`: prints how to register `ptc serve` with an agent client.
//! It only prints; it never writes a client's config or runs the client.
//! Binary-private, not part of the port.

use std::path::Path;

use clap::ValueEnum;
use serde_json::json;

/// The agent clients `mcp install` knows how to describe.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Client {
    Claude,
    Codex,
    Cursor,
}

/// POSIX single-quotes `s`, so a path with spaces or quotes survives a shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// True if `path` runs from a cargo `target/debug` or `target/release` folder.
fn is_build_folder(path: &Path) -> bool {
    let parts: Vec<_> = path.components().collect();
    parts.windows(2).any(|w| {
        w[0].as_os_str() == "target"
            && (w[1].as_os_str() == "debug" || w[1].as_os_str() == "release")
    })
}

/// The registration text for `client`, for the binary at `exe`.
pub fn registration(client: Client, exe: &str, durable: bool) -> String {
    let mut args = vec!["serve"];
    if durable {
        args.push("--durable");
    }
    match client {
        Client::Claude => format!(
            "claude mcp add --scope user ptc -- {} {}",
            shell_quote(exe),
            args.join(" ")
        ),
        Client::Codex => {
            // A JSON string is also a valid TOML basic string.
            let quoted = json!(exe);
            let list = format!(
                "[{}]",
                args.iter()
                    .map(|a| json!(a).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            // Codex refuses a tool that needs approval when its approval
            // policy is "never" (and always in `codex exec`), so ptc's tools
            // are pre-approved; `approve` acts for the user, so it always asks.
            let mut tools = vec!["code"];
            if durable {
                tools.extend(["pending", "reject", "save_snippet"]);
            }
            let mut text = format!(
                "Add to ~/.codex/config.toml:\n\n[mcp_servers.ptc]\ncommand = {quoted}\nargs = {list}\ntool_timeout_sec = 600"
            );
            text.push_str(if durable {
                "\n\n# Codex runs ptc's tools without asking; approve acts for you, so it always asks."
            } else {
                "\n\n# Codex runs ptc's code tool without asking."
            });
            for tool in &tools {
                text.push_str(&format!(
                    "\n\n[mcp_servers.ptc.tools.{tool}]\napproval_mode = \"approve\""
                ));
            }
            if durable {
                text.push_str("\n\n[mcp_servers.ptc.tools.approve]\napproval_mode = \"prompt\"");
            }
            text
        }
        Client::Cursor => {
            let config = json!({"mcpServers": {"ptc": {"command": exe, "args": args}}});
            format!("Add to ~/.cursor/mcp.json:\n\n{config}")
        }
    }
}

/// Prints the registration for `client` to stdout, and any notes to stderr.
pub fn run(client: Client, durable: bool) -> anyhow::Result<()> {
    let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("finding ptc's path: {e}"))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    if is_build_folder(&exe) {
        eprintln!(
            "ptc: warning: this is a build-folder binary; run `make install` and use ~/.cargo/bin/ptc instead"
        );
    }
    println!("{}", registration(client, &exe.to_string_lossy(), durable));
    eprintln!("ptc serve reads its MCP servers from ~/.ptc/config.toml (or $PTC_CONFIG).");
    if durable {
        eprintln!("The durable runtime keeps its database in ~/.ptc/runtime.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("/a b/ptc"), "'/a b/ptc'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn claude_line_quotes_the_path_only() {
        assert_eq!(
            registration(Client::Claude, "/x y/ptc", true),
            "claude mcp add --scope user ptc -- '/x y/ptc' serve --durable"
        );
    }

    #[test]
    fn codex_and_cursor_name_their_files() {
        let codex = registration(Client::Codex, "/p/ptc", false);
        assert!(codex.contains("[mcp_servers.ptc]\ncommand = \"/p/ptc\"\nargs = [\"serve\"]\n"));
        assert!(codex.contains("[mcp_servers.ptc.tools.code]\napproval_mode = \"approve\""));
        assert!(!codex.contains("tools.approve") && !codex.contains("tools.pending"));
        assert!(codex.contains("\n# Codex runs ptc's code tool without asking.\n"));
        assert!(!codex.contains("default_tools_approval_mode"));
        let cursor = registration(Client::Cursor, "/p/ptc", true);
        // Without the `preserve-order` feature the keys come out sorted.
        let json = if cfg!(feature = "preserve-order") {
            r#"{"mcpServers":{"ptc":{"command":"/p/ptc","args":["serve","--durable"]}}}"#
        } else {
            r#"{"mcpServers":{"ptc":{"args":["serve","--durable"],"command":"/p/ptc"}}}"#
        };
        assert!(cursor.ends_with(json));
    }

    #[test]
    fn durable_codex_approves_four_tools_and_prompts_for_approve() {
        let codex = registration(Client::Codex, "/p/ptc", true);
        assert!(codex.contains("args = [\"serve\", \"--durable\"]\n"));
        for tool in ["code", "pending", "reject", "save_snippet"] {
            assert!(
                codex.contains(&format!(
                    "[mcp_servers.ptc.tools.{tool}]\napproval_mode = \"approve\""
                )),
                "{tool}: {codex}"
            );
        }
        assert!(codex.contains("[mcp_servers.ptc.tools.approve]\napproval_mode = \"prompt\""));
        assert!(!codex.contains("default_tools_approval_mode"));
        // The comment sits above the sub-tables.
        let comment = codex.find("# Codex runs ptc's tools").expect("comment");
        assert!(comment < codex.find("[mcp_servers.ptc.tools.").expect("tables"));
    }

    #[test]
    fn build_folders_are_recognised() {
        assert!(is_build_folder(Path::new("/r/target/debug/ptc")));
        assert!(!is_build_folder(Path::new("/home/u/.cargo/bin/ptc")));
    }
}
