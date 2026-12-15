//! End to end: an MCP client (standing in for Claude Code or Codex) talks to
//! `ptc serve`, which talks to the demo MCP server from `examples/`.

use std::path::PathBuf;

use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Value, json};

fn demo_server() -> PathBuf {
    // `cargo test` builds examples next to the binaries.
    let ptc = PathBuf::from(env!("CARGO_BIN_EXE_ptc"));
    ptc.parent().unwrap().join("examples").join("demo_server")
}

struct Session {
    client: rmcp::service::RunningService<rmcp::RoleClient, ()>,
    _dir: TempDir,
}

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start(name: &str) -> Session {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "scripts_dir = {:?}\n\n[servers.demo]\ncommand = {:?}\n",
            dir.join("scripts").display().to_string(),
            demo_server().display().to_string()
        ),
    )
    .unwrap();
    let cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_ptc")).configure(|c| {
        c.arg("--config").arg(&config).arg("serve");
    });
    let client = ().serve(TokioChildProcess::new(cmd).unwrap()).await.unwrap();
    Session {
        client,
        _dir: TempDir(dir),
    }
}

async fn call(s: &Session, tool: &str, args: Value) -> (bool, String) {
    let result = s
        .client
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let v = serde_json::to_value(&result).unwrap();
    let text = v["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!v["isError"].as_bool().unwrap_or(false), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn exposes_the_ptc_tools() {
    let s = start("tools").await;
    let tools = s.client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    for expected in [
        "search",
        "describe",
        "execute",
        "save_script",
        "list_scripts",
        "run_script",
        "delete_script",
    ] {
        assert!(names.contains(&expected.to_string()), "{names:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finds_and_describes_upstream_tools() {
    let s = start("search").await;
    let (ok, out) = call(&s, "search", json!({ "query": "items" })).await;
    assert!(ok && out.contains("demo.list_items"), "{out}");
    let (ok, out) = call(&s, "describe", json!({ "names": ["demo.add"] })).await;
    assert!(ok, "{out}");
    assert!(out.contains("demo.add(args: {"), "{out}");
    assert!(out.contains("a: number;"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_original_tool_names_and_suggests_for_typos() {
    let s = start("names").await;
    let code = r#"const a = await demo["list-items"]({ prefix: "ban" }); const b = await demo.list_items({ prefix: "ban" }); return [a.length, b.length, a[0].name];"#;
    let (ok, out) = call(&s, "execute", json!({ "code": code })).await;
    assert!(ok, "{out}");
    let result: Value = serde_json::from_str(out.split("\n\n(").next().unwrap()).unwrap();
    assert_eq!(result, json!([1, 1, "banana"]), "{out}");
    let (ok, out) = call(&s, "describe", json!({ "names": ["demo.list-items"] })).await;
    assert!(ok && out.contains("demo.list_items(args: {"), "{out}");
    let (ok, out) = call(&s, "execute", json!({ "code": "await demo.listitems({})" })).await;
    assert!(
        !ok && out.contains("demo.listitems is not a tool. Did you mean demo.list_items?"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn chains_tool_calls_and_returns_only_the_result() {
    let s = start("execute").await;
    let code = r#"
        const items = await demo.list_items({ prefix: "ap" });
        const sums = await Promise.all(items.map(i => demo.add({ a: i.stock, b: 1 })));
        const git = await cli.sh("echo ok");
        console.log(`checked ${items.length} items`);
        return { names: items.map(i => i.name), totals: sums.map(s => s.sum), shell: git.stdout.trim() };
    "#;
    let (ok, out) = call(&s, "execute", json!({ "code": code })).await;
    assert!(ok, "{out}");
    let result: Value = serde_json::from_str(out.split("\n\nLogs:").next().unwrap()).unwrap();
    assert_eq!(
        result,
        json!({ "names": ["apple", "apricot"], "totals": [11, 21], "shell": "ok" })
    );
    assert!(out.contains("checked 2 items"), "{out}");
    assert!(out.contains("(4 calls,"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_errors_throw_inside_the_script() {
    let s = start("errors").await;
    let code = r#"try { await demo.fail({}); return "no error"; } catch (e) { return e.message; }"#;
    let (ok, out) = call(&s, "execute", json!({ "code": code })).await;
    assert!(ok, "{out}");
    assert!(out.starts_with("\"out of stock\""), "{out}");
    let (ok, out) = call(&s, "execute", json!({ "code": "await demo.nope({})" })).await;
    assert!(!ok && out.contains("demo.nope is not a tool"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn saves_and_reuses_scripts() {
    let s = start("scripts").await;
    let (ok, out) = call(
        &s,
        "save_script",
        json!({
            "name": "stock_of",
            "description": "Total stock of items starting with a prefix.",
            "args": "{ prefix: string }",
            "code": "const items = await demo.list_items({ prefix: args.prefix }); return items.reduce((t, i) => t + i.stock, 0);"
        }),
    )
    .await;
    assert!(ok, "{out}");
    let (ok, out) = call(&s, "list_scripts", json!({})).await;
    assert!(ok && out.contains("scripts.stock_of"), "{out}");
    let (ok, out) = call(
        &s,
        "run_script",
        json!({ "name": "stock_of", "args": { "prefix": "ap" } }),
    )
    .await;
    assert!(ok && out.starts_with("30"), "{out}");
    // A script can call a saved script.
    let (ok, out) = call(
        &s,
        "execute",
        json!({ "code": "return (await scripts.stock_of({ prefix: 'b' })) * 2;" }),
    )
    .await;
    assert!(ok && out.starts_with("20"), "{out}");
    let (ok, _) = call(&s, "delete_script", json!({ "name": "stock_of" })).await;
    assert!(ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn search_lists_disabled_servers() {
    let dir = std::env::temp_dir().join(format!("ptc-e2e-disabled-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = TempDir(dir.clone());
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "scripts_dir = {:?}\n\n[servers.sleeper]\ncommand = \"true\"\ndisabled = true\n",
            dir.join("scripts").display().to_string()
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ptc"))
        .arg("--config")
        .arg(&config)
        .args(["search", ""])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("sleeper is disabled in ptc's config"),
        "{stdout}"
    );
}
