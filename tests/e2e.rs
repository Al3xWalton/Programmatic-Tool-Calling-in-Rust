//! End to end: an MCP client (standing in for Claude Code or Codex) talks to
//! the real `ptc serve`, which talks to the demo MCP server in `examples/`.

use std::path::PathBuf;

use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Value, json};

/// `cargo test` builds examples next to the binaries.
fn demo_server() -> PathBuf {
    let ptc = PathBuf::from(env!("CARGO_BIN_EXE_ptc"));
    ptc.parent()
        .and_then(|deps_or_debug| {
            let direct = deps_or_debug.join("examples").join("demo_server");
            if direct.exists() {
                Some(direct)
            } else {
                deps_or_debug
                    .parent()
                    .map(|p| p.join("examples").join("demo_server"))
            }
        })
        .unwrap_or_default()
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Session {
    client: RunningService<RoleClient, ()>,
    _dir: TempDir,
}

/// Starts `ptc serve` with a config made of `servers` (TOML tables).
async fn start(name: &str, servers: &str) -> Session {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let guard = TempDir(dir.clone());
    let config = dir.join("config.toml");
    std::fs::write(&config, servers).expect("config");
    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_ptc")).configure(|c| {
        c.arg("serve").arg("--config").arg(&config);
    });
    let transport = TokioChildProcess::new(cmd).expect("spawn ptc");
    let client = ().serve(transport).await.expect("handshake with ptc");
    Session {
        client,
        _dir: guard,
    }
}

fn demo_config() -> String {
    format!(
        "[servers.demo]\ncommand = {:?}\n",
        demo_server().display().to_string()
    )
}

/// Runs `code` through the `code` tool: (is_error, text).
async fn run(s: &Session, code: &str) -> (bool, String) {
    let args = json!({ "code": code });
    let result = s
        .client
        .call_tool(
            CallToolRequestParams::new("code")
                .with_arguments(args.as_object().cloned().unwrap_or_default()),
        )
        .await
        .expect("code call");
    let v = serde_json::to_value(&result).expect("json");
    let text = v["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    (v["isError"].as_bool().unwrap_or(false), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_one_code_tool_that_declares_the_demo_tools() {
    let s = start("list", &demo_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "code");
    let description = tools[0].description.as_deref().unwrap_or_default();
    assert!(description.contains("codemode"), "{description}");
    for name in ["demo_add", "demo_greet", "demo_fail"] {
        assert!(description.contains(name), "{name} missing: {description}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn chains_two_tools_in_one_run() {
    let s = start("chain", &demo_config()).await;
    let (is_error, text) = run(
        &s,
        r#"async () => {
            const s = await codemode.demo_add({ a: 2, b: 3 });
            const g = await codemode.demo_greet({ name: "Ada" + s.sum });
            return { sum: s.sum, greeting: g };
        }"#,
    )
    .await;
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).expect("json result");
    assert_eq!(value, json!({"sum": 5, "greeting": "Hello, Ada5!"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_tool_throws_and_can_be_caught() {
    let s = start("fail", &demo_config()).await;
    let (is_error, text) = run(
        &s,
        r#"async () => {
            try { await codemode.demo_fail({}); return "no throw"; }
            catch (e) { return { caught: String(e.message ?? e) }; }
        }"#,
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(text.contains("demo failure"), "{text}");

    let (is_error, text) = run(&s, "async () => await codemode.demo_fail({})").await;
    assert!(is_error, "{text}");
    assert!(text.starts_with("Error: "), "{text}");
    assert!(text.contains("demo failure"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn console_log_does_not_break_the_reply() {
    let s = start("console", &demo_config()).await;
    let (is_error, text) = run(
        &s,
        r#"async () => { console.log("hello", { a: 1 }); return 42; }"#,
    )
    .await;
    assert!(!is_error, "{text}");
    assert_eq!(text, "42");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_server_is_skipped_and_the_rest_work() {
    let config = format!(
        "{}\n[servers.broken]\ncommand = \"/nonexistent/ptc-no-such-server\"\n",
        demo_config()
    );
    let s = start("broken", &config).await;
    let tools = s.client.list_all_tools().await.expect("list");
    let description = tools[0].description.as_deref().unwrap_or_default();
    assert!(description.contains("demo_add"));
    assert!(!description.contains("broken_"));
    let (is_error, text) = run(
        &s,
        "async () => (await codemode.demo_add({ a: 1, b: 1 })).sum",
    )
    .await;
    assert!(!is_error, "{text}");
    assert_eq!(text, "2");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_config_still_serves_the_code_tool() {
    let s = start("empty", "").await;
    let tools = s.client.list_all_tools().await.expect("list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "code");
    let (is_error, text) = run(&s, "async () => 1 + 1").await;
    assert!(!is_error, "{text}");
    assert_eq!(text, "2");
}
