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
    dir: PathBuf,
    _dir: TempDir,
}

/// Starts `ptc serve` with a config made of `servers` (TOML tables).
async fn start(name: &str, servers: &str) -> Session {
    start_with(name, servers, &[]).await
}

/// Starts `ptc serve --durable` with its runtime directory at `<temp>/runtime`.
async fn start_durable(name: &str, servers: &str) -> Session {
    start_with(name, servers, &["--durable", "--db-dir", "runtime"]).await
}

/// `extra` are more `serve` arguments; a relative `--db-dir` value is made
/// relative to the test's temp dir, so no test touches the real `~/.ptc`.
async fn start_with(name: &str, servers: &str, extra: &[&str]) -> Session {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let guard = TempDir(dir.clone());
    let config = dir.join("config.toml");
    std::fs::write(&config, servers).expect("config");
    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_ptc")).configure(|c| {
        c.arg("serve").arg("--config").arg(&config);
        let mut args = extra.iter();
        while let Some(arg) = args.next() {
            c.arg(arg);
            if *arg == "--db-dir"
                && let Some(value) = args.next()
            {
                c.arg(dir.join(value));
            }
        }
    });
    let transport = TokioChildProcess::new(cmd).expect("spawn ptc");
    let client = ().serve(transport).await.expect("handshake with ptc");
    Session {
        client,
        dir,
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

// -- ptc serve --durable --

#[tokio::test(flavor = "multi_thread")]
async fn durable_lists_one_code_tool_that_names_the_demo_global() {
    let s = start_durable("d-list", &demo_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "code");
    let description = tools[0].description.as_deref().unwrap_or_default();
    assert!(
        description.contains("The ONLY globals are `demo` and `codemode`"),
        "{description}"
    );
    assert!(description.contains("- `demo`"), "{description}");
    assert_eq!(tools[0].input_schema["required"], json!(["code"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_completes_a_run_and_keeps_calls_out_of_the_reply() {
    let s = start_durable("d-add", &demo_config()).await;
    let (is_error, text) = run(&s, "async () => await demo.add({ a: 1, b: 2 })").await;
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(value["status"], "completed", "{text}");
    assert_eq!(value["result"], json!({"sum": 3}), "{text}");
    assert!(value["executionId"].is_string(), "{text}");
    assert!(value.get("calls").is_none(), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_a_failing_tool_ends_the_run_with_status_error() {
    let s = start_durable("d-fail", &demo_config()).await;
    let (is_error, text) = run(&s, "async () => await demo.fail({})").await;
    assert!(is_error, "{text}");
    let value: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(value["status"], "error", "{text}");
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("demo failure"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_search_finds_the_demo_tool() {
    let s = start_durable("d-search", &demo_config()).await;
    let (is_error, text) = run(&s, r#"async () => await codemode.search("add")"#).await;
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(value["status"], "completed", "{text}");
    assert!(text.contains("demo.add"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_rejects_input_without_code() {
    let s = start_durable("d-invalid", &demo_config()).await;
    let result = s
        .client
        .call_tool(CallToolRequestParams::new("code").with_arguments(Default::default()))
        .await
        .expect("a tool error, not a protocol error");
    let v = serde_json::to_value(&result).expect("json");
    assert_eq!(v["isError"], true);
    let text = v["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        text.starts_with("Invalid arguments for tool code"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_creates_the_runtime_directory_under_db_dir() {
    let s = start_durable("d-dir", &demo_config()).await;
    let (is_error, text) = run(&s, "async () => await demo.add({ a: 1, b: 1 })").await;
    assert!(!is_error, "{text}");
    let runtime = s.dir.join("runtime");
    assert!(runtime.is_dir(), "{} missing", runtime.display());
    let files: Vec<_> = std::fs::read_dir(&runtime)
        .expect("read runtime dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        files.iter().any(|f| f.ends_with(".sqlite")),
        "no database in {files:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&runtime)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_truncates_a_huge_result() {
    let s = start_durable("d-big", &demo_config()).await;
    let (is_error, text) = run(&s, r#"async () => "x".repeat(100000)"#).await;
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(value["status"], "completed", "{text}");
    let result = value["result"].as_str().expect("string result");
    assert!(result.len() < 30000, "{} chars", result.len());
    assert!(result.contains("--- TRUNCATED ---"), "{result}");
}
