//! ptc's configuration: the MCP servers `ptc serve` connects to.
//!
//! The file is TOML, `~/.ptc/config.toml` by default, with one
//! `[servers.<name>]` table per server (the format of ptc's proof of
//! concept, so an existing file keeps working). Keys ptc doesn't know, such
//! as the proof of concept's `scripts_dir` and `[cli]`, are ignored. ptc
//! only reads this file; it never writes it.
//!
//! The file can hold secrets (`env`, `headers`), so no message built here
//! quotes a value from it: errors name the server and the file, and a file
//! that doesn't parse is reported by line number only.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

/// The environment variable that names the config file.
pub const CONFIG_ENV: &str = "PTC_CONFIG";

#[derive(Debug, Default, Deserialize)]
struct Config {
    #[serde(default)]
    servers: BTreeMap<String, ServerConfig>,
}

/// One MCP server: a command to start (stdio) or a URL (streamable HTTP).
#[derive(Debug, Default, Clone, Deserialize)]
pub struct ServerConfig {
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
    /// Tool names, as the server lists them, that pause for the user's
    /// approval in `--durable` mode. Empty by default: nothing is gated unless
    /// listed. Plain `ptc serve` has no approvals and ignores it.
    #[serde(default)]
    pub requires_approval: Vec<String>,
    /// Where this server's stored sign-in lives (`auth/` beside the config
    /// file). Not read from the file: `parse` sets it.
    #[serde(skip)]
    pub auth_dir: Option<PathBuf>,
}

/// The servers to connect to, plus a message for each entry that was skipped.
#[derive(Debug, Default)]
pub struct Loaded {
    pub servers: BTreeMap<String, ServerConfig>,
    pub problems: Vec<String>,
    /// One line for each server whose name scripts see changed
    /// (`aws-mcp` is `aws_mcp`). Not problems: the server is kept.
    pub notices: Vec<String>,
}

/// Where the config lives: `--config`, else `PTC_CONFIG`, else
/// `~/.ptc/config.toml`. Takes its inputs as arguments so tests don't need
/// to touch the process environment. `None` only when there is no home
/// directory and nothing else was given.
pub fn resolve_path(
    flag: Option<PathBuf>,
    env: Option<OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    flag.or_else(|| env.filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| home.map(|h| h.join(".ptc").join("config.toml")))
}

/// [`resolve_path`] with the real environment and home directory.
pub fn default_path(flag: Option<PathBuf>) -> Option<PathBuf> {
    resolve_path(flag, std::env::var_os(CONFIG_ENV), dirs::home_dir())
}

/// Whether a file's `mode` lets group or others read, write or run it. The
/// config can hold tokens (`headers`, `env`), so it should be owner-only.
fn too_open(mode: u32) -> bool {
    mode & 0o077 != 0
}

/// Warns once per run, on stderr, when the config at `path` is open to
/// group or others. It never refuses and never changes the file.
fn warn_if_open(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    let open = std::fs::metadata(path).is_ok_and(|m| too_open(m.permissions().mode()));
    if open && !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "ptc: {} can be read by other users, and it may hold tokens; run: chmod 600 {}",
            path.display(),
            path.display()
        );
    }
}

/// Reads and validates the config at `path`. A missing file means no
/// servers. Bad entries land in `problems` and are left out of `servers`.
pub fn load(path: &Path) -> Result<Loaded> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    warn_if_open(path);
    parse(&text, path)
}

fn parse(text: &str, path: &Path) -> Result<Loaded> {
    let line_of = |span: Option<std::ops::Range<usize>>| {
        span.map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1)
    };
    // Syntax first: its messages describe the syntax, not the values.
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        anyhow!(
            "{} is not valid TOML: {} (line {})",
            path.display(),
            e.message(),
            line_of(e.span()).unwrap_or(0)
        )
    })?;
    // Shape second: serde's messages can quote a value, so only the line is shown.
    let config: Config = toml::from_str(text).map_err(|e: toml::de::Error| {
        anyhow!(
            "{} has a wrong type in [servers] (line {}); check that args and requires_approval are lists of strings and env, headers and cwd are the right kind",
            path.display(),
            line_of(e.span()).unwrap_or(0)
        )
    })?;

    let mut loaded = Loaded::default();
    for (name, mut server) in config.servers {
        server.auth_dir = Some(crate::auth::auth_dir(path));
        if server.disabled {
            continue;
        }
        // A misspelt approval key would leave tools ungated, so it fails
        // closed. Other unknown keys stay ignored: older configs carry some.
        if let Some(key) = misspelt_approval_key(&table, &name) {
            loaded.problems.push(format!(
                "server \"{name}\" skipped: unknown key `{key}`; did you mean `requires_approval`? (in {})",
                path.display()
            ));
            continue;
        }
        match validate(&name, &server) {
            Ok(()) => {
                loaded.servers.insert(name, server);
            }
            Err(problem) => loaded
                .problems
                .push(format!("{problem} (in {})", path.display())),
        }
    }
    resolve_script_names(&mut loaded, path);
    Ok(loaded)
}

/// Scripts see a server under its name sanitized into a JavaScript identifier
/// (`aws-mcp` is `aws_mcp`). Two servers can sanitize to the same identifier:
/// the first by name order keeps it and the other is skipped, with a problem
/// naming both. A rename that happens is noted, once per server.
fn resolve_script_names(loaded: &mut Loaded, path: &Path) {
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    let mut dropped = Vec::new();
    for name in loaded.servers.keys() {
        let script = script_name(name);
        if let Some(first) = taken.get(&script) {
            loaded.problems.push(format!(
                "server \"{name}\" skipped: scripts would see it as {script}, the same as server \"{first}\" (in {})",
                path.display()
            ));
            dropped.push(name.clone());
            continue;
        }
        if script != *name {
            loaded.notices.push(format!(
                "server \"{name}\" is available to scripts as {script}"
            ));
        }
        taken.insert(script, name.clone());
    }
    for name in dropped {
        loaded.servers.remove(&name);
    }
}

/// The name scripts use for a server: Code Mode's own sanitizing, so the
/// hub prefix, the durable global and `codemode.<server>_<tool>` agree.
pub fn script_name(name: &str) -> String {
    ptc::sanitize_tool_name(name)
}

/// A key under `[servers.<name>]` that looks like a misspelt
/// `requires_approval`: it isn't exactly that, and once lowercased with runs
/// of one letter collapsed ("approval" becomes "aproval") it starts with
/// "requir" or contains "aprov".
fn misspelt_approval_key(table: &toml::Table, server: &str) -> Option<String> {
    table
        .get("servers")?
        .get(server)?
        .as_table()?
        .keys()
        .find(|k| *k != "requires_approval" && looks_like_approval_key(k))
        .cloned()
}

fn looks_like_approval_key(key: &str) -> bool {
    let mut folded = String::new();
    for c in key.to_lowercase().chars() {
        if !folded.ends_with(c) {
            folded.push(c);
        }
    }
    folded.starts_with("requir") || folded.contains("aprov")
}

fn validate(name: &str, server: &ServerConfig) -> Result<(), String> {
    if server.requires_approval.iter().any(|t| t.trim().is_empty()) {
        return Err(format!(
            "server \"{name}\" skipped: `requires_approval` has an empty entry; list tool names, e.g. [\"create_issue\"]"
        ));
    }
    match (&server.command, &server.url) {
        (Some(_), None) | (None, Some(_)) => Ok(()),
        (None, None) => Err(format!(
            "server \"{name}\" skipped: set exactly one of `command` and `url`, or `disabled = true`"
        )),
        (Some(_), Some(_)) => Err(format!(
            "server \"{name}\" skipped: it has both `command` and `url`; keep one"
        )),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_owner_access_is_not_too_open() {
        assert!(!too_open(0o600));
        assert!(!too_open(0o400));
        assert!(!too_open(0o700));
        assert!(too_open(0o644));
        assert!(too_open(0o640));
        assert!(too_open(0o604));
        assert!(too_open(0o660));
    }

    #[test]
    fn a_0644_file_is_flagged_and_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ptc-config-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode();
        assert!(too_open(mode(&file)));
        assert!(load(&file).is_ok(), "an open file still loads");
        assert_eq!(mode(&file) & 0o777, 0o644, "the file is not changed");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!too_open(mode(&file)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    fn load_text(text: &str) -> Result<Loaded> {
        parse(text, Path::new("test.toml"))
    }

    #[test]
    fn parses_the_proof_of_concept_format_and_ignores_unknown_keys() {
        let loaded = load_text(
            r#"
scripts_dir = "/somewhere"

[cli]
timeout_ms = 5000

[servers.github]
url = "https://example.com/mcp"
headers = { Authorization = "Bearer x" }
future_key = 1

[servers.fs]
command = "npx"
args = ["-y", "server"]
env = { A = "b" }
cwd = "/tmp"

[servers.off]
disabled = true
"#,
        )
        .unwrap();
        assert!(loaded.problems.is_empty());
        let names: Vec<_> = loaded.servers.keys().cloned().collect();
        assert_eq!(names, ["fs", "github"]);
        let fs = &loaded.servers["fs"];
        assert_eq!(fs.command.as_deref(), Some("npx"));
        assert_eq!(fs.args, ["-y", "server"]);
        assert_eq!(fs.env["A"], "b");
        assert_eq!(fs.cwd.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(
            loaded.servers["github"].headers["Authorization"],
            "Bearer x"
        );
    }

    #[test]
    fn path_precedence_is_flag_then_env_then_home() {
        let flag = Some(PathBuf::from("/flag.toml"));
        let env = Some(OsString::from("/env.toml"));
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            resolve_path(flag.clone(), env.clone(), home.clone()),
            Some(PathBuf::from("/flag.toml"))
        );
        assert_eq!(
            resolve_path(None, env, home.clone()),
            Some(PathBuf::from("/env.toml"))
        );
        assert_eq!(
            resolve_path(None, Some(OsString::new()), home),
            Some(PathBuf::from("/home/u/.ptc/config.toml"))
        );
        assert_eq!(resolve_path(None, None, None), None);
    }

    #[test]
    fn a_missing_file_means_no_servers() {
        let dir = tempfile_dir("missing");
        let loaded = load(&dir.join("nope.toml")).unwrap();
        assert!(loaded.servers.is_empty() && loaded.problems.is_empty());
    }

    #[test]
    fn loads_a_file_from_disk() {
        let dir = tempfile_dir("disk");
        let path = dir.join("c.toml");
        std::fs::write(&path, "[servers.a]\ncommand = \"x\"\n").unwrap();
        assert_eq!(load(&path).unwrap().servers.len(), 1);
    }

    #[test]
    fn a_name_that_is_not_an_identifier_is_sanitized_and_noted() {
        let loaded = load_text("[servers.\"aws-mcp\"]\ncommand = \"x\"\n[servers.\"1a\"]\ncommand = \"x\"\n[servers.ok_1]\ncommand = \"x\"\n").unwrap();
        // The config name stays the key; scripts see script_name(key).
        assert_eq!(
            loaded.servers.keys().collect::<Vec<_>>(),
            ["1a", "aws-mcp", "ok_1"]
        );
        assert!(loaded.problems.is_empty());
        assert_eq!(
            loaded.notices,
            [
                "server \"1a\" is available to scripts as _1a",
                "server \"aws-mcp\" is available to scripts as aws_mcp"
            ]
        );
        assert_eq!(script_name("aws-mcp"), "aws_mcp");
    }

    #[test]
    fn two_names_that_sanitize_alike_keep_the_first_and_skip_the_other() {
        let loaded = load_text(
            "[servers.aws_mcp]\ncommand = \"x\"\n[servers.\"aws-mcp\"]\ncommand = \"x\"\n",
        )
        .unwrap();
        // "aws-mcp" sorts before "aws_mcp", so it is the first.
        assert_eq!(loaded.servers.keys().collect::<Vec<_>>(), ["aws-mcp"]);
        assert_eq!(loaded.problems.len(), 1);
        let p = &loaded.problems[0];
        assert!(
            p.contains("\"aws_mcp\" skipped")
                && p.contains("\"aws-mcp\"")
                && p.contains("test.toml")
        );
        assert_eq!(loaded.notices.len(), 1);
    }

    #[test]
    fn neither_or_both_of_command_and_url_is_reported() {
        let loaded = load_text(
            "[servers.none]\nargs = []\n[servers.both]\ncommand = \"x\"\nurl = \"http://h\"\n",
        )
        .unwrap();
        assert!(loaded.servers.is_empty());
        assert_eq!(loaded.problems.len(), 2);
    }

    #[test]
    fn problems_never_quote_env_or_headers() {
        let loaded = load_text(
            "[servers.both]\ncommand = \"x\"\nurl = \"http://h\"\nenv = { K = \"s3cret-env\" }\nheaders = { A = \"s3cret-header\" }\n",
        )
        .unwrap();
        let all = loaded.problems.join("\n");
        assert!(!all.contains("s3cret"));
    }

    #[test]
    fn a_disabled_server_is_not_validated() {
        let loaded = load_text("[servers.\"bad name\"]\ndisabled = true\n").unwrap();
        assert!(loaded.servers.is_empty() && loaded.problems.is_empty());
    }

    #[test]
    fn broken_toml_is_an_error_without_values() {
        let e = load_text("[servers.a]\ncommand = \"s3cret\n").unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("test.toml") && msg.contains("line"));
        assert!(!msg.contains("s3cret"));
    }

    #[test]
    fn a_wrong_type_is_an_error_without_values() {
        let e = load_text("[servers.a]\ncommand = \"x\"\nargs = \"s3cret\"\n").unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("line 3"));
        assert!(!msg.contains("s3cret"));
    }

    #[test]
    fn requires_approval_defaults_to_empty_and_parses_a_list() {
        let loaded = load_text(
            "[servers.a]\ncommand = \"x\"\n[servers.b]\ncommand = \"x\"\nrequires_approval = [\"create_issue\", \"delete\"]\n",
        )
        .unwrap();
        assert!(loaded.servers["a"].requires_approval.is_empty());
        assert_eq!(
            loaded.servers["b"].requires_approval,
            ["create_issue", "delete"]
        );
    }

    #[test]
    fn a_misspelt_approval_key_skips_the_server() {
        for key in [
            "require_approval",
            "needs_approval",
            "RequiresApproval",
            "requires_aproval",
            "reqires_approval",
            "required_approval",
            "needs_aproval",
            "auto_approve",
        ] {
            let loaded = load_text(&format!(
                "[servers.a]\ncommand = \"x\"\n{key} = [\"t\"]\n[servers.b]\ncommand = \"x\"\nfuture_key = 1\ntype = \"stdio\"\nprovider = \"p\"\ntimeout = 5\n"
            ))
            .unwrap();
            assert!(!loaded.servers.contains_key("a"), "{key}");
            assert!(
                loaded.servers.contains_key("b"),
                "other unknown keys stay ignored"
            );
            assert!(
                loaded.problems[0].contains(key)
                    && loaded.problems[0].contains("requires_approval"),
                "{:?}",
                loaded.problems
            );
        }
    }

    #[test]
    fn an_empty_requires_approval_entry_is_reported_and_skipped() {
        for entry in ["\"\"", "\"  \""] {
            let loaded = load_text(&format!(
                "[servers.a]\ncommand = \"x\"\nrequires_approval = [{entry}]\n"
            ))
            .unwrap();
            assert!(loaded.servers.is_empty());
            assert!(
                loaded.problems[0].contains("requires_approval"),
                "{:?}",
                loaded.problems
            );
        }
    }

    #[test]
    fn a_non_string_requires_approval_entry_is_an_error_without_values() {
        let e = load_text("[servers.a]\ncommand = \"x\"\nrequires_approval = [1]\n").unwrap_err();
        assert!(format!("{e:#}").contains("line 3"));
        let e = load_text("[servers.a]\ncommand = \"x\"\nrequires_approval = \"s3cret\"\n")
            .unwrap_err();
        assert!(!format!("{e:#}").contains("s3cret"));
    }

    fn tempfile_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ptc-config-test-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
