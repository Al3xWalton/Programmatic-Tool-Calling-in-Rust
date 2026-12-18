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
fn example(name: &str) -> PathBuf {
    let ptc = PathBuf::from(env!("CARGO_BIN_EXE_ptc"));
    ptc.parent()
        .and_then(|deps_or_debug| {
            let direct = deps_or_debug.join("examples").join(name);
            if direct.exists() {
                Some(direct)
            } else {
                deps_or_debug
                    .parent()
                    .map(|p| p.join("examples").join(name))
            }
        })
        .unwrap_or_default()
}

fn demo_server() -> PathBuf {
    example("demo_server")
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
    call(s, "code", json!({ "code": code })).await
}

/// Calls the tool `name` with `args`: (is_error, text).
async fn call(s: &Session, name: &str, args: Value) -> (bool, String) {
    let result = s
        .client
        .call_tool(
            CallToolRequestParams::new(name.to_string())
                .with_arguments(args.as_object().cloned().unwrap_or_default()),
        )
        .await
        .expect("tool call");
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

fn hyphenated_config() -> String {
    format!(
        "[servers.\"demo-server\"]\ncommand = {:?}\n",
        demo_server().display().to_string()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hyphenated_server_name_is_called_with_underscores() {
    let s = start("hyphen", &hyphenated_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
    let description = tools[0].description.as_deref().unwrap_or_default();
    assert!(description.contains("demo_server_add"), "{description}");
    let (is_error, text) = run(
        &s,
        "async () => (await codemode.demo_server_add({ a: 4, b: 5 })).sum",
    )
    .await;
    assert!(!is_error, "{text}");
    assert_eq!(text, "9");
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_a_hyphenated_server_name_is_a_global_with_underscores() {
    let s = start_durable("d-hyphen", &hyphenated_config()).await;
    let (is_error, text) = run(&s, "async () => await demo_server.add({ a: 4, b: 5 })").await;
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(value["status"], "completed", "{text}");
    assert_eq!(value["result"], json!({"sum": 9}), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plain_description_puts_the_instructions_before_the_types() {
    let s = start("desc-order", &demo_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
    let d = tools[0].description.as_deref().unwrap_or_default();
    assert!(d.starts_with("Execute code to achieve a goal."), "{d}");
    let available = d.find("Available:\n").expect("Available: present");
    let instructions = d
        .find("Write an async arrow function")
        .expect("instructions");
    let convention = d
        .find("codemode.<server>_<tool>(input)")
        .expect("convention");
    let example = d.find("codemode.demo_").expect("example uses a real tool");
    assert!(instructions < available && convention < available && example < available);
    assert!(d[available..].contains("demo_add"), "{d}");
    assert!(!d[..available].contains("{{"), "{d}");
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
async fn durable_lists_the_code_tool_first_and_it_names_the_demo_global() {
    let s = start_durable("d-list", &demo_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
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

// -- approvals --

/// The demo server with `greet` gated behind approval.
fn gated_config() -> String {
    format!("{}requires_approval = [\"greet\"]\n", demo_config())
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

/// Starts a gated run of `code` that must pause: its execution id.
async fn pause(s: &Session, code: &str) -> String {
    let (is_error, text) = run(s, code).await;
    assert!(!is_error, "{text}");
    let v = json_of(&text);
    assert_eq!(v["status"], "paused", "{text}");
    v["executionId"].as_str().expect("execution id").to_string()
}

/// The one pending action of run `id`, as `pending` shows it.
async fn pending_action_of(s: &Session, id: &str) -> Value {
    let (is_error, text) = call(s, "pending", json!({ "executionId": id })).await;
    assert!(!is_error, "{text}");
    let listed = json_of(&text);
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{text}");
    listed[0].clone()
}

/// Approves run `id` by naming its pending action exactly, as the host's
/// permission prompt would show it.
async fn approve_pending(s: &Session, id: &str) -> (bool, String) {
    let action = pending_action_of(s, id).await;
    call(s, "approve", action).await
}

const GREET: &str = r#"async () => await demo.greet({ name: "Ada" })"#;

#[tokio::test(flavor = "multi_thread")]
async fn approvals_durable_lists_the_five_tools() {
    let s = start_durable("a-list", &gated_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
    let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        ["approve", "code", "pending", "reject", "save_snippet"]
    );
    for name in ["approve", "reject"] {
        let tool = tools.iter().find(|t| t.name == name).expect("tool");
        let d = tool.description.as_deref().unwrap_or_default();
        assert!(
            d.contains("acts for the USER") && d.contains("Never call it on your own"),
            "{d}"
        );
    }
    let pending = tools.iter().find(|t| t.name == "pending").expect("pending");
    assert_eq!(
        pending.annotations.as_ref().and_then(|a| a.read_only_hint),
        Some(true)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gated_call_pauses_and_approve_completes_it() {
    let s = start_durable("a-approve", &gated_config()).await;
    let id = pause(&s, GREET).await;

    let (is_error, text) = run(&s, GREET).await;
    assert!(!is_error, "{text}");
    let second = json_of(&text);
    let first_pending = &second["pending"][0];
    assert_eq!(first_pending["connector"], "demo");
    assert_eq!(first_pending["method"], "greet");
    assert_eq!(first_pending["args"], json!({"name": "Ada"}));
    assert!(second.get("calls").is_none(), "{text}");

    let (is_error, text) = call(&s, "pending", json!({ "executionId": id })).await;
    assert!(!is_error, "{text}");
    let listed = json_of(&text);
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{text}");
    assert_eq!(listed[0]["method"], "greet");
    assert_eq!(listed[0]["executionId"], id.as_str());

    let (is_error, text) = approve_pending(&s, &id).await;
    assert!(!is_error, "{text}");
    let done = json_of(&text);
    assert_eq!(done["status"], "completed", "{text}");
    assert!(text.contains("Hello, Ada!"), "{text}");

    let (_, text) = call(&s, "pending", json!({ "executionId": id })).await;
    assert_eq!(json_of(&text), json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn reject_ends_a_paused_run_and_approve_then_refuses() {
    let s = start_durable("a-reject", &gated_config()).await;
    let id = pause(&s, GREET).await;
    let (_, text) = call(&s, "pending", json!({ "executionId": id })).await;
    let seq = json_of(&text)[0]["seq"].clone();

    let (is_error, text) = call(&s, "reject", json!({ "executionId": id, "seq": seq })).await;
    assert!(!is_error, "{text}");
    assert_eq!(json_of(&text), json!({"rejected": true}));

    // The rejected run has nothing pending, so approve is refused.
    let (is_error, text) = call(
        &s,
        "approve",
        json!({"executionId": id, "seq": seq, "connector": "demo", "method": "greet", "args": {"name": "Ada"}}),
    )
    .await;
    assert!(is_error, "{text}");
    assert!(text.contains("does not match what is pending"), "{text}");

    // A second reject is a no-op, and says the action may have run.
    let (_, text) = call(&s, "reject", json!({ "executionId": id, "seq": seq })).await;
    assert_eq!(json_of(&text)["rejected"], false, "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_random_value_in_gated_args_diverges_on_resume() {
    let s = start_durable("a-diverge", &gated_config()).await;
    let id = pause(
        &s,
        r#"async () => await demo.greet({ name: "Ada" + Math.random() })"#,
    )
    .await;
    let (is_error, text) = approve_pending(&s, &id).await;
    assert!(is_error, "{text}");
    let v = json_of(&text);
    assert_eq!(v["status"], "error", "{text}");
    assert!(
        v["error"]
            .as_str()
            .unwrap_or_default()
            .contains("divergence"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_random_value_inside_a_step_resumes_cleanly() {
    let s = start_durable("a-step", &gated_config()).await;
    let id = pause(
        &s,
        r#"async () => {
            const r = await codemode.step("r", () => Math.random());
            return await demo.greet({ name: "Ada" + r });
        }"#,
    )
    .await;
    let (is_error, text) = approve_pending(&s, &id).await;
    assert!(!is_error, "{text}");
    assert_eq!(json_of(&text)["status"], "completed", "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_run_survives_a_restart_and_can_be_approved() {
    let first = start_durable("a-restart", &gated_config()).await;
    let id = pause(&first, GREET).await;
    let Session { client, dir, _dir } = first;
    client.cancel().await.expect("shut the first ptc down");

    // Same temp dir, so the same config and `--db-dir`; `_dir` keeps it alive.
    let second = start_durable("a-restart", &gated_config()).await;
    assert_eq!(second.dir, dir);
    let (_, text) = call(&second, "pending", json!({ "executionId": id })).await;
    assert_eq!(json_of(&text).as_array().map(Vec::len), Some(1), "{text}");
    let (is_error, text) = approve_pending(&second, &id).await;
    assert!(!is_error, "{text}");
    assert_eq!(json_of(&text)["status"], "completed", "{text}");
    assert!(text.contains("Hello, Ada!"), "{text}");
    drop(_dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_snippet_runs_from_a_new_run() {
    let s = start_durable("a-snippet", &demo_config()).await;
    let (is_error, text) = run(
        &s,
        "async (input) => (await demo.add({ a: (input && input.a) || 1, b: 2 })).sum",
    )
    .await;
    assert!(!is_error, "{text}");
    let id = json_of(&text)["executionId"]
        .as_str()
        .expect("id")
        .to_string();

    let (is_error, text) = call(
        &s,
        "save_snippet",
        json!({"name": "adder", "executionId": id, "description": "adds two to a"}),
    )
    .await;
    assert!(!is_error, "{text}");
    let snippet = json_of(&text);
    assert_eq!(snippet["name"], "adder");
    assert_eq!(snippet["description"], "adds two to a");

    let (is_error, text) = run(&s, r#"async () => await codemode.run("adder", { a: 5 })"#).await;
    assert!(!is_error, "{text}");
    let v = json_of(&text);
    assert_eq!(v["status"], "completed", "{text}");
    assert_eq!(v["result"], json!(7), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_with_a_different_action_is_refused_and_the_run_stays_paused() {
    let s = start_durable("a-mismatch", &gated_config()).await;
    let id = pause(&s, GREET).await;
    let action = pending_action_of(&s, &id).await;

    let mut wrong = action.clone();
    wrong["args"] = json!({"name": "EVIL"});
    let (is_error, text) = call(&s, "approve", wrong).await;
    assert!(is_error, "{text}");
    assert!(text.contains("does not match what is pending"), "{text}");
    assert!(text.contains("Ada"), "the pending action is shown: {text}");

    let mut no_args = action.clone();
    no_args.as_object_mut().expect("object").remove("args");
    let (is_error, text) = call(&s, "approve", no_args).await;
    assert!(is_error, "{text}");

    // Still paused, and the right action completes it.
    assert_eq!(pending_action_of(&s, &id).await, action);
    let (is_error, text) = call(&s, "approve", action).await;
    assert!(!is_error, "{text}");
    assert_eq!(json_of(&text)["status"], "completed", "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn save_snippet_refuses_to_replace_an_existing_name() {
    let s = start_durable("a-replace", &demo_config()).await;
    let (_, text) = run(&s, "async () => 1").await;
    let first = json_of(&text)["executionId"]
        .as_str()
        .expect("id")
        .to_string();
    let (_, text) = run(&s, "async () => 2").await;
    let second = json_of(&text)["executionId"]
        .as_str()
        .expect("id")
        .to_string();

    let (is_error, text) = call(
        &s,
        "save_snippet",
        json!({"name": "s", "executionId": first}),
    )
    .await;
    assert!(!is_error, "{text}");
    let (is_error, text) = call(
        &s,
        "save_snippet",
        json!({"name": "s", "executionId": second}),
    )
    .await;
    assert!(is_error, "{text}");
    assert!(text.contains("already exists"), "{text}");

    // The first snippet is untouched.
    let (_, text) = run(&s, r#"async () => await codemode.run("s")"#).await;
    assert_eq!(json_of(&text)["result"], json!(1), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_serve_leaves_out_tools_that_require_approval() {
    let s = start("p-gated", &gated_config()).await;
    let tools = s.client.list_all_tools().await.expect("list");
    let description = tools[0].description.as_deref().unwrap_or_default();
    assert!(description.contains("demo_add"), "{description}");
    assert!(!description.contains("demo_greet"), "{description}");
    let (is_error, text) = run(
        &s,
        r#"async () => await codemode.demo_greet({ name: "Ada" })"#,
    )
    .await;
    assert!(is_error, "{text}");
    let (is_error, text) = run(
        &s,
        "async () => (await codemode.demo_add({ a: 1, b: 2 })).sum",
    )
    .await;
    assert!(!is_error, "{text}");
    assert_eq!(text, "3");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn durable_refuses_a_db_dir_open_to_others() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("ptc-e2e-open-dir-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let _guard = TempDir(dir.clone());
    let open = dir.join("open");
    std::fs::create_dir(&open).expect("db dir");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let config = dir.join("config.toml");
    std::fs::write(&config, "").expect("config");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .args(["serve", "--durable", "--config"])
        .arg(&config)
        .arg("--db-dir")
        .arg(&open)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ptc");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("chmod 700") && stderr.contains("open"),
        "{stderr}"
    );
    // ptc did not change the folder.
    let mode = std::fs::metadata(&open).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
}

#[test]
fn version_prints_the_version_and_the_build_commit() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .arg("--version")
        .output()
        .expect("run ptc --version");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.trim_end();
    let version = env!("CARGO_PKG_VERSION");
    let stamp = line
        .strip_prefix(&format!("ptc {version} ("))
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected --version output: {line:?}"));
    if stamp == "unknown" {
        return; // built without git
    }
    let git = std::process::Command::new("git")
        .args([
            "-C",
            env!("CARGO_MANIFEST_DIR"),
            "rev-parse",
            "--short=7",
            "HEAD",
        ])
        .output();
    if let Some(git) = git.ok().filter(|o| o.status.success()) {
        let short = String::from_utf8_lossy(&git.stdout).trim().to_owned();
        assert!(
            stamp.starts_with(&format!("{short} ")),
            "{stamp:?} should start with {short}"
        );
    }
    // `<short> YYYY-MM-DD`, then `, modified` on a dirty build.
    let rest = stamp.split_once(' ').map_or("", |(_, r)| r);
    let date = rest.strip_suffix(", modified").unwrap_or(rest);
    let parts: Vec<&str> = date.split('-').collect();
    assert!(
        parts.len() == 3
            && parts.iter().map(|p| p.len()).eq([4, 2, 2])
            && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())),
        "bad date in {stamp:?}"
    );
}

/// Runs `ptc mcp install` with `args`; returns (exit code, stdout, stderr).
fn mcp_install(args: &[&str]) -> (Option<i32>, String, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .args(["mcp", "install"])
        .args(args)
        .env_remove("PTC_CONFIG")
        .output()
        .expect("run ptc mcp install");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The path `ptc mcp install` reports: the test binary, canonicalised.
fn ptc_path() -> String {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_ptc"));
    exe.canonicalize()
        .unwrap_or_else(|_| exe.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[test]
fn mcp_install_claude_prints_the_add_line() {
    let p = ptc_path();
    let (code, out, err) = mcp_install(&["--client", "claude"]);
    assert_eq!(code, Some(0));
    assert_eq!(
        out,
        format!("claude mcp add --scope user ptc -- '{p}' serve\n")
    );
    assert!(err.contains("~/.ptc/config.toml"), "{err}");
    assert!(!err.contains("durable runtime"), "{err}");
    let (_, out, err) = mcp_install(&["--client", "claude", "--durable"]);
    assert_eq!(
        out,
        format!("claude mcp add --scope user ptc -- '{p}' serve --durable\n")
    );
    assert!(err.contains("The durable runtime keeps its database in ~/.ptc/runtime."));
}

#[test]
fn mcp_install_codex_prints_the_toml_snippet() {
    let p = ptc_path();
    let (code, out, _) = mcp_install(&["--client", "codex"]);
    assert_eq!(code, Some(0));
    assert_eq!(
        out,
        format!(
            "Add to ~/.codex/config.toml:\n\n[mcp_servers.ptc]\ncommand = \"{p}\"\nargs = [\"serve\"]\ntool_timeout_sec = 600\n\n# Codex runs ptc's code tool without asking.\n\n[mcp_servers.ptc.tools.code]\napproval_mode = \"approve\"\n"
        )
    );
    let (_, out, _) = mcp_install(&["--client", "codex", "--durable"]);
    assert!(out.contains("args = [\"serve\", \"--durable\"]"), "{out}");
    assert!(
        out.contains("# Codex runs ptc's tools without asking; approve acts for you"),
        "{out}"
    );
    assert!(
        out.contains("[mcp_servers.ptc.tools.approve]\napproval_mode = \"prompt\""),
        "{out}"
    );
}

#[test]
fn mcp_install_cursor_prints_one_line_of_json() {
    let p = ptc_path();
    let (code, out, _) = mcp_install(&["--client", "cursor"]);
    assert_eq!(code, Some(0));
    // Without the `preserve-order` feature the keys come out sorted.
    let entry = if cfg!(feature = "preserve-order") {
        format!("{{\"command\":\"{p}\",\"args\":[\"serve\"]}}")
    } else {
        format!("{{\"args\":[\"serve\"],\"command\":\"{p}\"}}")
    };
    assert_eq!(
        out,
        format!("Add to ~/.cursor/mcp.json:\n\n{{\"mcpServers\":{{\"ptc\":{entry}}}}}\n")
    );
    let (_, out, _) = mcp_install(&["--client", "cursor", "--durable"]);
    assert!(out.contains(r#""args":["serve","--durable"]"#), "{out}");
}

#[test]
fn mcp_install_rejects_an_unknown_or_missing_client() {
    let (code, out, err) = mcp_install(&["--client", "vim"]);
    assert_eq!(code, Some(2));
    assert!(out.is_empty());
    assert!(
        err.contains("claude") && err.contains("codex") && err.contains("cursor"),
        "{err}"
    );
    let (code, _, _) = mcp_install(&[]);
    assert_eq!(code, Some(2));
}

#[test]
fn update_rejects_apply_with_json_before_running_git() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .args(["update", "--apply", "--json"])
        .output()
        .expect("run ptc update");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim(),
        "ptc: --apply prints progress, not JSON; run it without --json"
    );
}

/// A server that says why it died on stderr is left out with those words in
/// ptc's own line; a healthy server beside it is not affected.
#[test]
fn a_failed_server_says_why_in_the_left_out_line() {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-left-out-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let _guard = TempDir(dir.clone());
    let config = dir.join("config.toml");
    let servers = format!(
        "{}\n[servers.broken]\ncommand = \"sh\"\nargs = [\"-c\", \"echo 'demo: sign-in expired, run demo login' >&2; exit 1\"]\n",
        demo_config()
    );
    std::fs::write(&config, servers).expect("config");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .args(["serve", "--config"])
        .arg(&config)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ptc");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find(|l| l.starts_with("ptc: server \"broken\" left out:"))
        .unwrap_or_else(|| panic!("no left-out line: {stderr}"));
    assert!(
        line.contains("; its stderr said: demo: sign-in expired, run demo login"),
        "{line}"
    );
    assert!(!stderr.contains("server \"demo\" left out"), "{stderr}");
}

/// A `url` server's path and query can hold an API key: a failed connection
/// names the origin only.
#[test]
fn a_failed_url_server_shows_its_origin_and_nothing_more() {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-url-secret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let _guard = TempDir(dir.clone());
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        "[servers.remote]\nurl = \"http://127.0.0.1:1/mcp/PATHSECRET?api_key=QUERYSECRET\"\n",
    )
    .expect("config");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .args(["serve", "--config"])
        .arg(&config)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ptc");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("server \"remote\" left out"), "{stderr}");
    assert!(stderr.contains("http://127.0.0.1:1"), "{stderr}");
    assert!(!stderr.contains("PATHSECRET"), "{stderr}");
    assert!(!stderr.contains("QUERYSECRET"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reject_without_seq_rejects_the_only_pending_action() {
    let s = start_durable("a-reject-noseq", &gated_config()).await;
    let id = pause(&s, GREET).await;

    let (is_error, text) = call(&s, "reject", json!({ "executionId": id })).await;
    assert!(!is_error, "{text}");
    assert_eq!(json_of(&text), json!({"rejected": true}));

    let (_, text) = call(&s, "pending", json!({ "executionId": id })).await;
    assert_eq!(json_of(&text), json!([]));

    // Nothing is pending now, so a second reject without seq says so.
    let (is_error, text) = call(&s, "reject", json!({ "executionId": id })).await;
    assert!(is_error, "{text}");
    assert!(text.contains("Nothing is pending"), "{text}");
}

// ---- `ptc auth`, against the fake OAuth server in examples/ ----

/// The fake OAuth server, killed when dropped.
struct FakeOauth {
    base: String,
    _child: tokio::process::Child,
}

async fn start_fake_oauth(args: &[&str]) -> FakeOauth {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new(example("oauth_demo_server"))
        .args(args)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start the fake OAuth server");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
    let base = lines
        .next_line()
        .await
        .expect("read the fake server's address")
        .expect("the fake server printed its address");
    FakeOauth {
        base,
        _child: child,
    }
}

/// A temp dir with a config naming the fake server `fake`, a `command`
/// server `local` and a server `other` at an address nothing serves.
fn auth_dir_with_config(name: &str, fake: &FakeOauth) -> (TempDir, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-auth-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let guard = TempDir(dir.clone());
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[servers.fake]\nurl = \"{}/mcp\"\n\n[servers.local]\ncommand = \"echo\"\n\n[servers.hdr]\nurl = \"http://127.0.0.1:9/mcp\"\nheaders = {{ Authorization = \"Bearer x\" }}\n",
            fake.base
        ),
    )
    .expect("config");
    (guard, config)
}

/// Runs `ptc auth <args> --config <config>` to the end: (success, stdout, stderr).
fn ptc_auth(config: &std::path::Path, args: &[&str]) -> (bool, String, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .arg("auth")
        .args(args)
        .arg("--config")
        .arg(config)
        .output()
        .expect("run ptc auth");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `ptc auth login fake --no-browser`, with the "browser" played by reqwest:
/// it follows the sign-in address (and its redirect to ptc's loopback
/// listener). Returns (success, stdout, stderr).
async fn login_fake(config: &std::path::Path) -> (bool, String, String) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .args(["auth", "login", "fake", "--no-browser", "--config"])
        .arg(config)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start ptc auth login");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = BufReader::new(child.stderr.take().expect("stderr")).lines();
    let mut seen = String::new();
    let mut url = None;
    while let Some(line) = stderr.next_line().await.expect("read stderr") {
        seen.push_str(&line);
        seen.push('\n');
        if line.starts_with("http://") {
            url = Some(line);
            break;
        }
    }
    let url = url.unwrap_or_else(|| panic!("no sign-in address printed: {seen}"));
    // Someone else on this machine hits the listener first: a wrong state
    // (even with `error=`) and a wrong Host are turned away, and the real
    // sign-in below still completes.
    let parsed = reqwest::Url::parse(&url).expect("sign-in address");
    let query = |key: &str| {
        parsed
            .query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| panic!("no {key} in {url}"))
    };
    let (redirect, state) = (query("redirect_uri"), query("state"));
    let client = reqwest::Client::new();
    for forged in [
        format!("{redirect}?error=access_denied&state=wrong"),
        format!("{redirect}?code=evil&state=wrong"),
        format!("{redirect}?error=access_denied"),
    ] {
        let status = client.get(&forged).send().await.expect("forged").status();
        assert_eq!(status.as_u16(), 400, "{forged}");
    }
    let status = client
        .get(format!("{redirect}?code=evil&state={state}"))
        .header("host", "evil.example")
        .send()
        .await
        .expect("forged host")
        .status();
    assert_eq!(status.as_u16(), 400);
    let page = reqwest::get(&url)
        .await
        .expect("follow the sign-in address");
    assert!(page.status().is_success(), "browser got {}", page.status());
    while let Some(line) = stderr.next_line().await.expect("read stderr") {
        seen.push_str(&line);
        seen.push('\n');
    }
    let status = child.wait().await.expect("wait for ptc");
    let mut out = String::new();
    stdout.read_to_string(&mut out).await.expect("read stdout");
    (status.success(), out, seen)
}

fn assert_no_token_text(text: &str) {
    for secret in ["fake-access", "fake-refresh", "fake-code"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_login_status_and_logout_round_trip() {
    use std::os::unix::fs::PermissionsExt;
    let fake = start_fake_oauth(&[]).await;
    let (_guard, config) = auth_dir_with_config("round-trip", &fake);
    let file = config.parent().unwrap().join("auth").join("fake.json");

    let (ok, out, err) = login_fake(&config).await;
    assert!(ok, "login failed: {err}");
    assert_eq!(out.trim(), "Signed in to fake.");
    assert_no_token_text(&format!("{out}{err}"));
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);

    let (ok, text, _) = ptc_auth(&config, &["status"]);
    assert!(ok);
    assert!(text.contains("State    signed in"), "{text}");
    assert!(
        text.contains(&format!("Origin   {}\n", fake.base)),
        "{text}"
    );
    assert!(
        !text.contains("/mcp"),
        "status must not show the path: {text}"
    );
    assert!(text.contains("Renews   yes, on its own"), "{text}");
    assert!(text.contains("Expires  "), "{text}");
    assert!(text.contains("uses headers from the config"), "{text}");
    assert!(
        !text.contains("local"),
        "command servers are not listed: {text}"
    );
    assert_no_token_text(&text);

    let (ok, text, _) = ptc_auth(&config, &["status", "--json"]);
    assert!(ok);
    assert_no_token_text(&text);
    let report: Value = serde_json::from_str(&text).expect("status --json is JSON");
    let fake_row = report
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["server"] == "fake"))
        .expect("a row for fake");
    assert_eq!(fake_row["state"], "signed_in");
    assert_eq!(fake_row["origin"], fake.base.as_str());
    assert!(fake_row.get("url").is_none());
    assert_eq!(fake_row["renews"], true);
    assert!(
        fake_row["expires_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z'))
    );
    let hdr_row = report
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["server"] == "hdr"))
        .expect("a row for hdr");
    assert_eq!(hdr_row["state"], "uses_headers");

    let (ok, text, _) = ptc_auth(&config, &["logout", "fake"]);
    assert!(ok);
    assert_eq!(text.trim(), "Signed out of fake.");
    assert!(!file.exists());
    let (_, text, _) = ptc_auth(&config, &["status", "--json"]);
    assert!(text.contains("needs_sign_in"), "{text}");
    let (ok, text, _) = ptc_auth(&config, &["logout", "fake"]);
    assert!(ok);
    assert!(text.contains("Nothing stored"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_login_to_an_unknown_or_command_server_is_a_clear_error() {
    let fake = start_fake_oauth(&[]).await;
    let (_guard, config) = auth_dir_with_config("errors", &fake);
    let (ok, _, err) = ptc_auth(&config, &["login", "nope", "--no-browser"]);
    assert!(!ok);
    assert!(err.contains("no server named \"nope\""), "{err}");
    let (ok, _, err) = ptc_auth(&config, &["login", "local", "--no-browser"]);
    assert!(!ok);
    assert!(err.contains("only `url` servers sign in"), "{err}");
    let (ok, _, err) = ptc_auth(&config, &["logout", "local"]);
    assert!(!ok);
    assert!(err.contains("only `url` servers sign in"), "{err}");
}

// ---- `ptc serve` with a stored sign-in ----

/// A config with only the fake server as `fake`, plus `extra` TOML lines for
/// its table.
fn fake_only_config(name: &str, fake: &FakeOauth, extra: &str) -> (TempDir, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-signed-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let guard = TempDir(dir.clone());
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!("[servers.fake]\nurl = \"{}/mcp\"\n{extra}\n", fake.base),
    )
    .expect("config");
    (guard, config)
}

/// A running `ptc serve` and what it has written to stderr.
struct Served {
    session: Session,
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
}

impl Served {
    async fn stderr_text(&self) -> String {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        self.stderr.lock().unwrap().clone()
    }
}

async fn serve_config(guard: TempDir, config: &std::path::Path, extra: &[&str]) -> Served {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_ptc")).configure(|c| {
        c.arg("serve").arg("--config").arg(config).args(extra);
    });
    let (transport, stderr) = TokioChildProcess::builder(cmd)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ptc");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(stderr) = stderr {
        let seen = seen.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut text = seen.lock().unwrap();
                text.push_str(&line);
                text.push('\n');
            }
        });
    }
    let client = ().serve(transport).await.expect("handshake with ptc");
    Served {
        session: Session {
            client,
            dir: config.parent().unwrap().to_path_buf(),
            _dir: guard,
        },
        stderr: seen,
    }
}

/// Signs in to the fake server, as the user would.
async fn sign_in(config: &std::path::Path) {
    let (ok, _, err) = login_fake(config).await;
    assert!(ok, "login failed: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_calls_a_signed_in_server_in_plain_and_durable_mode() {
    let fake = start_fake_oauth(&[]).await;
    let (guard, config) = fake_only_config("modes", &fake, "");
    sign_in(&config).await;
    // The first server must not remove the temp dir when it is dropped.
    let unused = TempDir(PathBuf::from("/nonexistent-never-removed"));
    let plain = serve_config(unused, &config, &[]).await;
    let (is_error, text) = run(&plain.session, "async () => await codemode.fake_whoami({})").await;
    assert!(!is_error, "{text}");
    assert!(text.contains("fake-user"), "{text}");
    let stderr = plain.stderr_text().await;
    assert_no_token_text(&format!("{text}{stderr}"));
    assert!(!stderr.contains("left out"), "{stderr}");
    drop(plain);

    let db = config.parent().unwrap().join("runtime");
    let durable = serve_config(
        guard,
        &config,
        &["--durable", "--db-dir", db.to_str().unwrap()],
    )
    .await;
    let (is_error, text) = run(&durable.session, "async () => await fake.whoami({})").await;
    assert!(!is_error, "{text}\n{}", durable.stderr_text().await);
    assert!(text.contains("fake-user"), "{text}");
    assert_no_token_text(&format!("{text}{}", durable.stderr_text().await));
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_refreshes_an_expired_token_and_the_stored_file_changes() {
    let fake = start_fake_oauth(&["--expires-in", "5"]).await;
    let (guard, config) = fake_only_config("refresh", &fake, "");
    sign_in(&config).await;
    let file = config.parent().unwrap().join("auth").join("fake.json");
    let before = std::fs::read(&file).expect("stored sign-in");
    // Past 5 seconds minus rmcp's refresh margin: the token is due.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let served = serve_config(guard, &config, &[]).await;
    let (is_error, text) = run(
        &served.session,
        "async () => await codemode.fake_whoami({})",
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(text.contains("fake-user"), "{text}");
    let after = std::fs::read(&file).expect("stored sign-in");
    assert_ne!(before, after, "the refresh should have rotated the tokens");
    assert_no_token_text(&format!("{text}{}", served.stderr_text().await));
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_leaves_out_a_server_that_was_never_signed_in() {
    let fake = start_fake_oauth(&[]).await;
    let (guard, config) = fake_only_config("never", &fake, "");
    let served = serve_config(guard, &config, &[]).await;
    let stderr = served.stderr_text().await;
    assert!(
        stderr.contains("server \"fake\" left out: needs a sign-in: run `ptc auth login fake`"),
        "{stderr}"
    );
    assert!(stderr.contains("config headers"), "{stderr}");
    assert!(!stderr.contains("doesn't support yet"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_leaves_out_a_server_whose_refresh_is_rejected() {
    let fake = start_fake_oauth(&["--expires-in", "5", "--reject-refresh"]).await;
    let (guard, config) = fake_only_config("rejected", &fake, "");
    sign_in(&config).await;
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let served = serve_config(guard, &config, &[]).await;
    let stderr = served.stderr_text().await;
    assert!(
        stderr.contains(
            "server \"fake\" left out: its sign-in has expired or was revoked: run `ptc auth login fake`"
        ),
        "{stderr}"
    );
    assert_no_token_text(&stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_keeps_sending_the_configs_headers_with_the_token() {
    let fake = start_fake_oauth(&["--require-header", "x-ptc-test=yes"]).await;
    let (guard, config) = fake_only_config("headers", &fake, "headers = { X-Ptc-Test = \"yes\" }");
    sign_in(&config).await;
    let served = serve_config(guard, &config, &[]).await;
    let (is_error, text) = run(
        &served.session,
        "async () => await codemode.fake_whoami({})",
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(text.contains("fake-user"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_sign_in_replaces_an_authorization_header_in_the_config() {
    let fake = start_fake_oauth(&["--require-header", "x-other=v"]).await;
    let (guard, config) = fake_only_config(
        "authz",
        &fake,
        "headers = { Authorization = \"Bearer wrong\", X-Other = \"v\" }",
    );
    sign_in(&config).await;
    let served = serve_config(guard, &config, &[]).await;
    let (is_error, text) = run(
        &served.session,
        "async () => await codemode.fake_whoami({})",
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(text.contains("fake-user"), "{text}");
    let stderr = served.stderr_text().await;
    assert!(!stderr.contains("left out"), "{stderr}");
    assert_no_token_text(&format!("{text}{stderr}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cross_origin_redirect_never_receives_the_token() {
    // Another "host" (a different port) that records whether anyone connects.
    let other = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = other.local_addr().unwrap().port();
    let target = format!("http://127.0.0.1:{port}/mcp");
    let fake = start_fake_oauth(&["--redirect-mcp-to", &target]).await;
    let (guard, config) = fake_only_config("redirect", &fake, "");
    sign_in(&config).await;
    let served = serve_config(guard, &config, &[]).await;
    let stderr = served.stderr_text().await;
    assert!(stderr.contains("server \"fake\" left out"), "{stderr}");
    let connected =
        tokio::time::timeout(std::time::Duration::from_millis(300), other.accept()).await;
    assert!(connected.is_err(), "the redirect target was contacted");
    assert_no_token_text(&stderr);
}
