//! Port of packages/codemode/src/run-code.ts (codemode 0.5.9, 4d40001).
//!
//! `run_code` normalizes the model's code and runs it through any `Executor`.

use crate::executor_types::{ConnectorBinding, ExecuteOptions, Executor, ResolvedProvider};
use crate::normalize::normalize_code;
use crate::shared::CodeOutput;

// Rust port: the TypeScript takes one object; the arguments are positional
// here. A thrown `Error` is `Err(message)`.
pub async fn run_code(
    code: &str,
    executor: &dyn Executor,
    providers: Vec<ResolvedProvider>,
    connectors: Option<Vec<ConnectorBinding>>,
) -> Result<CodeOutput, String> {
    // `connectors?.length ? { connectors } : undefined`
    let options = match connectors {
        Some(connectors) if !connectors.is_empty() => Some(ExecuteOptions { connectors }),
        _ => None,
    };
    let execute_result = executor
        .execute(&normalize_code(code), providers, options)
        .await;

    // Rust port: `if (executeResult.error)` is falsy for an empty string.
    if let Some(error) = execute_result.error.as_ref().filter(|e| !e.is_empty()) {
        let log_ctx = match &execute_result.logs {
            Some(logs) if !logs.is_empty() => format!("\n\nConsole output:\n{}", logs.join("\n")),
            _ => String::new(),
        };
        return Err(format!("Code execution failed: {error}{log_ctx}"));
    }

    Ok(match execute_result.logs {
        Some(logs) if !logs.is_empty() => CodeOutput {
            result: execute_result.result,
            logs: Some(logs),
        },
        _ => CodeOutput {
            result: execute_result.result,
            logs: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{QuickJsExecutor, QuickJsExecutorOptions};
    use crate::executor_types::{BoxFuture, ConnectorTarget, ExecuteResult};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    // Rust port: extra tests (not in run-code.ts, which has no test file)

    fn executor() -> QuickJsExecutor {
        QuickJsExecutor::new(QuickJsExecutorOptions::default())
    }

    #[tokio::test]
    async fn returns_the_result() {
        let out = run_code("async () => 1 + 2", &executor(), vec![], None).await;
        assert_eq!(
            out,
            Ok(CodeOutput {
                result: Some(json!(3)),
                logs: None
            })
        );
    }

    #[tokio::test]
    async fn returns_logs_when_present() {
        let out = run_code(
            "async () => { console.log('hi', 2); return 'x'; }",
            &executor(),
            vec![],
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.result, Some(json!("x")));
        assert_eq!(out.logs, Some(vec!["hi 2".to_string()]));
    }

    #[tokio::test]
    async fn omits_logs_when_there_are_none() {
        let out = run_code("async () => 'x'", &executor(), vec![], None)
            .await
            .unwrap();
        assert_eq!(out.logs, None);
    }

    #[tokio::test]
    async fn fails_with_the_error_message() {
        let out = run_code(
            "async () => { throw new Error('boom'); }",
            &executor(),
            vec![],
            None,
        )
        .await;
        assert_eq!(out, Err("Code execution failed: boom".to_string()));
    }

    #[tokio::test]
    async fn fails_with_the_error_and_console_output() {
        let out = run_code(
            "async () => { console.log('a'); console.log('b'); throw new Error('boom'); }",
            &executor(),
            vec![],
            None,
        )
        .await;
        assert_eq!(
            out,
            Err("Code execution failed: boom\n\nConsole output:\na\nb".to_string())
        );
    }

    struct Recorder {
        seen: Mutex<Vec<Option<ExecuteOptions>>>,
        code: Mutex<Vec<String>>,
    }

    impl Executor for Recorder {
        fn execute<'a>(
            &'a self,
            code: &'a str,
            _providers: Vec<ResolvedProvider>,
            options: Option<ExecuteOptions>,
        ) -> BoxFuture<'a, ExecuteResult> {
            self.seen.lock().unwrap().push(options);
            self.code.lock().unwrap().push(code.to_string());
            Box::pin(async { ExecuteResult::default() })
        }
    }

    struct NoopConnector;

    impl ConnectorTarget for NoopConnector {
        fn call_tool(
            &self,
            _method: String,
            _args: Option<Value>,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async { Ok(Value::Null) })
        }
    }

    #[tokio::test]
    async fn passes_no_options_for_an_empty_or_missing_connectors_list() {
        let rec = Recorder {
            seen: Mutex::new(vec![]),
            code: Mutex::new(vec![]),
        };
        run_code("async () => 1", &rec, vec![], Some(vec![]))
            .await
            .unwrap();
        run_code("async () => 1", &rec, vec![], None).await.unwrap();
        let seen = rec.seen.lock().unwrap();
        assert!(seen.iter().all(Option::is_none));
        assert_eq!(seen.len(), 2);
        assert_eq!(rec.code.lock().unwrap()[0], normalize_code("async () => 1"));
    }

    #[tokio::test]
    async fn passes_a_non_empty_connectors_list_on() {
        let rec = Recorder {
            seen: Mutex::new(vec![]),
            code: Mutex::new(vec![]),
        };
        let binding = ConnectorBinding {
            name: "c".into(),
            binding: Arc::new(NoopConnector),
        };
        run_code("async () => 1", &rec, vec![], Some(vec![binding]))
            .await
            .unwrap();
        let seen = rec.seen.lock().unwrap();
        let opts = seen[0].as_ref().unwrap();
        assert_eq!(opts.connectors.len(), 1);
        assert_eq!(opts.connectors[0].name, "c");
    }

    struct Fixed(ExecuteResult);

    impl Executor for Fixed {
        fn execute<'a>(
            &'a self,
            _code: &'a str,
            _providers: Vec<ResolvedProvider>,
            _options: Option<ExecuteOptions>,
        ) -> BoxFuture<'a, ExecuteResult> {
            let r = self.0.clone();
            Box::pin(async move { r })
        }
    }

    #[tokio::test]
    async fn an_empty_error_string_counts_as_no_error() {
        let exec = Fixed(ExecuteResult {
            result: Some(json!(7)),
            error: Some(String::new()),
            logs: None,
        });
        let out = run_code("async () => 7", &exec, vec![], None).await;
        assert_eq!(
            out,
            Ok(CodeOutput {
                result: Some(json!(7)),
                logs: None
            })
        );
    }
}
