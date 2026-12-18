//! Port of packages/codemode/src/connectors/toolset.ts (codemode 0.5.9, 4d40001).
//!
//! ToolSetConnector — adapt an AI SDK `ToolSet` to the connector model.
//!
//! Each tool in the set becomes one connector tool under a single namespace
//! (default `"tools"`). Tools with `needsApproval` map to `requiresApproval`:
//! calling one pauses the run durably until the host approves
//! (`runtime.approve()`), then the run resumes where it stopped — the
//! runtime's pause/approve/resume flow, not the AI SDK's per-call approval.
//! A function-valued `needsApproval` cannot be evaluated against sandbox
//! arguments ahead of time, so it conservatively always requires approval.

use std::collections::HashMap;
#[cfg(test)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use super::base::{
    CodemodeConnector, ConnectorState, ConnectorTool, ConnectorTools, connector_execute,
};
use crate::executor_types::BoxFuture;
use crate::tool::extract_fns;
use crate::tool_types::{ToolDescriptors, generate_types};
use crate::utils::sanitize_tool_name;

// Rust port: `ToolDescriptors` stands in for the AI SDK's `ToolSet`.
pub struct ToolSetConnectorOptions {
    /// The namespace the sandbox sees, e.g. `"tools"` → `tools.getWeather(...)`.
    /// Defaults to `"tools"`. (`"codemode"` is reserved for the platform SDK.)
    pub name: Option<String>,
    /// Extra model guidance, surfaced with the connector's type block.
    pub instructions: Option<String>,
    /// The AI SDK tools to expose.
    pub tools: ToolDescriptors,
}

// Rust port: not ported: the Workers `ctx` parameter of the constructor.
pub struct ToolSetConnector {
    options: ToolSetConnectorOptions,
    state: ConnectorState,
    warned_skipped: AtomicBool,
    // Rust port: lets a test count the warnings without capturing stderr. It
    // exists only under `cfg(test)`.
    #[cfg(test)]
    warnings: Mutex<Vec<String>>,
}

impl ToolSetConnector {
    pub fn new(options: ToolSetConnectorOptions) -> Self {
        Self {
            options,
            state: ConnectorState::default(),
            warned_skipped: AtomicBool::new(false),
            #[cfg(test)]
            warnings: Mutex::new(Vec::new()),
        }
    }

    fn warn(&self, message: &str) {
        eprintln!("{message}");
        #[cfg(test)]
        if let Ok(mut warnings) = self.warnings.lock() {
            warnings.push(message.to_string());
        }
    }

    /// Only tools with an `execute` function can run inside the sandbox.
    /// Execute-less tools (client-side / provider-executed) are excluded from
    /// both the runtime bindings and the generated types — advertising a method
    /// the sandbox can't call would send the model down a dead end.
    // Rust port: `"execute" in t && typeof t.execute === "function"` is
    // `execute.is_some()`.
    fn executable_tools(&self) -> ToolDescriptors {
        let mut executable = ToolDescriptors::new();
        let mut skipped: Vec<&str> = Vec::new();
        for (tool_name, t) in &self.options.tools {
            if t.execute.is_some() {
                executable.insert(tool_name.clone(), t.clone());
            } else {
                skipped.push(tool_name);
            }
        }
        if !skipped.is_empty() && !self.warned_skipped.swap(true, Ordering::SeqCst) {
            self.warn(&format!(
                "[codemode] ToolSetConnector \"{}\" skipped tools without \
                 an execute function (client-side or provider-executed): \
                 {}. They are not callable from sandboxed code.",
                self.name(),
                skipped.join(", ")
            ));
        }
        executable
    }
}

/// Convenience constructor mirroring `stateConnector` / `new BrowserConnector`.
pub fn tool_set_connector(options: ToolSetConnectorOptions) -> ToolSetConnector {
    ToolSetConnector::new(options)
}

impl CodemodeConnector for ToolSetConnector {
    // Rust port: `??` keeps an empty name.
    fn name(&self) -> String {
        self.options
            .name
            .clone()
            .unwrap_or_else(|| "tools".to_string())
    }

    fn instructions(&self) -> Option<String> {
        self.options.instructions.clone()
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    // Rust port: not ported: the `asSchema` conversion of the input schema, the
    // AI SDK v4 `parameters` fallback, a function-valued `description`
    // (TypeScript drops it), and `outputJsonSchema` with its try/catch and
    // `standardOutputJsonSchema`: every schema here is already JSON Schema.
    // `needs_approval` stands in for `true` or a function.
    // Rust port: `execute` is the `ToolFn` from `extract_fns`, which validates
    // the first argument with `jsonschema` and returns the AI SDK's "Type
    // validation failed..." error: the `schema.validate` branch. With a null
    // schema it does not validate, which is the plain `execute(args)` branch.
    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        Box::pin(async move {
            let executable = self.executable_tools();
            let mut fns = extract_fns(&executable);
            let mut out = ConnectorTools::new();
            let mut sources: HashMap<String, String> = HashMap::new();
            for (tool_name, t) in executable {
                let name = sanitize_tool_name(&tool_name);
                if let Some(existing) = sources.get(&name) {
                    return Err(format!(
                        "Tools \"{existing}\" and \"{tool_name}\" on {} both \
                         map to \"{name}\" — rename one of them.",
                        self.name()
                    ));
                }
                sources.insert(name.clone(), tool_name.clone());

                let Some(f) = fns.shift_remove(&tool_name) else {
                    continue;
                };
                out.insert(
                    name,
                    ConnectorTool {
                        description: t.description,
                        input_schema: (!t.input_schema.is_null()).then_some(t.input_schema),
                        output_schema: t.output_schema.filter(|schema| !schema.is_null()),
                        requires_approval: t.needs_approval,
                        replay: None,
                        execute: connector_execute(move |args, _ctx| {
                            f(vec![args.unwrap_or(Value::Null)])
                        }),
                        revert: None,
                    },
                );
            }
            Ok(out)
        })
    }

    /// Generate the sandbox type block from the original AI SDK schemas (Zod or
    /// `jsonSchema()` wrappers) rather than the converted JSON Schema, preserving
    /// field descriptions as `@param` lines. Restricted to the same executable
    /// subset that `tools()` exposes, so the types never advertise a method the
    /// sandbox can't call.
    fn get_type_script_types(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async move { Ok(generate_types(&self.executable_tools(), &self.name())) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use serde_json::json;

    use super::*;
    use crate::connectors::describe::describe_target;
    use crate::executor_types::tool_fn;
    use crate::tool_types::ToolDescriptor;

    fn tool(description: Option<&str>, input_schema: Value, execute: bool) -> ToolDescriptor {
        ToolDescriptor {
            description: description.map(str::to_string),
            input_schema,
            output_schema: None,
            execute: execute.then(|| tool_fn(|_args| async { Ok(json!("ok")) })),
            needs_approval: false,
        }
    }

    fn connector(name: Option<&str>, tools: Vec<(&str, ToolDescriptor)>) -> ToolSetConnector {
        tool_set_connector(ToolSetConnectorOptions {
            name: name.map(str::to_string),
            instructions: None,
            tools: tools.into_iter().map(|(n, t)| (n.to_string(), t)).collect(),
        })
    }

    fn warnings(c: &ToolSetConnector) -> Vec<String> {
        c.warnings.lock().map(|w| w.clone()).unwrap_or_default()
    }

    fn object_schema(properties: Value) -> Value {
        let required: Vec<&String> = properties
            .as_object()
            .map(|p| p.keys().collect())
            .unwrap_or_default();
        json!({"type": "object", "properties": properties, "required": required})
    }

    mod tool_set_connector {
        use super::*;

        #[test]
        fn defaults_to_the_tools_namespace_and_honors_a_custom_name() {
            assert_eq!(connector(None, vec![]).name(), "tools");
            assert_eq!(connector(Some("crm"), vec![]).name(), "crm");
        }

        #[tokio::test]
        async fn adapts_executable_tools_mapping_needs_approval_to_requires_approval() {
            let mut get_weather = tool(
                Some("Get the weather"),
                object_schema(json!({"city": {"type": "string"}})),
                true,
            );
            get_weather.execute = Some(tool_fn(|args| async move {
                let city = args[0]["city"].as_str().unwrap_or_default().to_string();
                Ok(json!(format!("sunny in {city}")))
            }));
            let mut send_email = tool(
                Some("Send an email"),
                object_schema(json!({"to": {"type": "string"}})),
                true,
            );
            send_email.needs_approval = true;
            // Rust port: the function-valued `needsApproval: async () => false`
            // is `needs_approval: true`, which is how a function is represented.
            let mut delete_user = tool(
                Some("Delete a user"),
                object_schema(json!({"id": {"type": "string"}})),
                true,
            );
            delete_user.needs_approval = true;
            let c = connector(
                None,
                vec![
                    ("getWeather", get_weather),
                    ("sendEmail", send_email),
                    ("deleteUser", delete_user),
                ],
            );

            let desc = c.describe().await.expect("describe");
            let mut keys: Vec<&String> = desc.descriptors.keys().collect();
            keys.sort();
            assert_eq!(keys, ["deleteUser", "getWeather", "sendEmail"]);
            let annotations = desc.annotations.expect("annotations");
            assert_eq!(annotations.get("getWeather"), None);
            let approval = |name: &str| annotations.get(name).and_then(|a| a.requires_approval);
            assert_eq!(approval("sendEmail"), Some(true));
            assert_eq!(approval("deleteUser"), Some(true));

            assert_eq!(
                c.execute_tool("getWeather", Some(json!({"city": "Lisbon"})), None)
                    .await,
                Ok(json!("sunny in Lisbon"))
            );
        }

        #[tokio::test]
        async fn forwards_output_schemas_into_connector_descriptors() {
            // Rust port: the Zod output schema is the JSON Schema it converts to.
            let mut get_dashboard = tool(
                None,
                object_schema(json!({"token": {"type": "string"}})),
                true,
            );
            get_dashboard.output_schema = Some(object_schema(
                json!({"token": {"type": "string"}, "title": {"type": "string"}}),
            ));
            let no_output = tool(None, object_schema(json!({})), true);
            let c = connector(
                None,
                vec![("getDashboard", get_dashboard), ("noOutput", no_output)],
            );

            let desc = c.describe().await.expect("describe");
            let output = desc.descriptors["getDashboard"]
                .output_schema
                .clone()
                .expect("output schema");
            assert_eq!(output["type"], "object");
            assert_eq!(output["properties"]["token"]["type"], "string");
            assert_eq!(output["properties"]["title"]["type"], "string");
            // `required` lists the properties in the map's order, which is
            // insertion order only with the `preserve-order` feature: it is a
            // set, so compare it sorted.
            let mut required: Vec<&str> = output["required"]
                .as_array()
                .expect("required")
                .iter()
                .map(|v| v.as_str().expect("name"))
                .collect();
            required.sort();
            assert_eq!(required, ["title", "token"]);
            assert_eq!(desc.descriptors["noOutput"].output_schema, None);
        }

        // Rust port: not ported: "omits an output schema that cannot be converted without failing other tools": needs `jsonSchema(() => { throw })`; every schema here is already a JSON Schema `Value`, so there is no conversion to fail.
        // Rust port: not ported: "describes the value an output schema produces, not its input": needs Zod's input and output sides (`.default()`, `.pipe()`, `.transform()`).
        // Rust port: not ported: "awaits schemas that convert asynchronously": needs the AI SDK's lazy and promise schemas; there is no conversion to await.
        // Rust port: not ported: "omits an output schema whose async conversion rejects": needs a rejecting lazy schema; there is no conversion to reject.

        #[tokio::test]
        async fn shows_the_output_type_in_durable_describe() {
            let mut get_dashboard = tool(
                None,
                object_schema(json!({"token": {"type": "string"}})),
                true,
            );
            get_dashboard.output_schema = Some(object_schema(json!({"title": {"type": "string"}})));
            let c = connector(Some("vantage"), vec![("getDashboard", get_dashboard)]);

            let desc = c.describe().await.expect("describe");
            let out = describe_target("vantage.getDashboard", &[desc], None);
            assert!(
                out.types.contains("type GetDashboardOutput = {"),
                "{}",
                out.types
            );
            assert!(out.types.contains("title: string"), "{}", out.types);
        }

        #[tokio::test]
        async fn validates_args_against_the_tool_schema_before_executing() {
            let count = Arc::new(AtomicUsize::new(0));
            let counter = count.clone();
            let mut strict = tool(None, object_schema(json!({"n": {"type": "number"}})), true);
            strict.execute = Some(tool_fn(move |_args| {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Ok(json!("ok")) }
            }));
            let c = connector(None, vec![("strict", strict)]);

            let bad = c
                .execute_tool("strict", Some(json!({"n": "not a number"})), None)
                .await;
            assert!(bad.is_err());
            assert_eq!(count.load(Ordering::SeqCst), 0);

            assert_eq!(
                c.execute_tool("strict", Some(json!({"n": 1})), None).await,
                Ok(json!("ok"))
            );
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn excludes_execute_less_tools_from_both_bindings_and_generated_types() {
            let c = connector(
                None,
                vec![
                    (
                        "serverSide",
                        tool(Some("Runs on the server"), object_schema(json!({})), true),
                    ),
                    (
                        "clientSide",
                        tool(
                            Some("Forwarded to the client"),
                            object_schema(json!({"prompt": {"type": "string"}})),
                            false,
                        ),
                    ),
                ],
            );

            let desc = c.describe().await.expect("describe");
            assert_eq!(desc.descriptors.keys().collect::<Vec<_>>(), ["serverSide"]);

            // The sandbox types must not advertise a method the sandbox can't call.
            let types = c.get_type_script_types().await.expect("types");
            assert!(types.contains("serverSide"));
            assert!(!types.contains("clientSide"));

            let warned = warnings(&c);
            assert_eq!(warned.len(), 1);
            assert!(warned[0].contains("clientSide"));
        }

        #[tokio::test]
        async fn rejects_tools_whose_sanitized_names_collide() {
            let c = connector(
                None,
                vec![
                    ("get-weather", tool(None, object_schema(json!({})), true)),
                    ("get_weather", tool(None, object_schema(json!({})), true)),
                ],
            );
            let err = c.describe().await.expect_err("collision");
            assert!(err.contains("get_weather"), "{err}");
            assert_eq!(
                err,
                "Tools \"get-weather\" and \"get_weather\" on tools both map to \"get_weather\" — rename one of them."
            );
        }
    }

    // Rust port: extra tests (not in toolset-connector.test.ts)

    #[tokio::test]
    async fn the_type_declaration_is_named_after_the_connector() {
        let c = connector(
            Some("crm"),
            vec![("a", tool(None, object_schema(json!({})), true))],
        );
        let types = c.get_type_script_types().await.expect("types");
        assert!(types.contains("declare const crm"), "{types}");
        assert!(!types.contains("declare const tools"), "{types}");
    }

    #[test]
    fn an_empty_custom_name_stays_empty() {
        assert_eq!(connector(Some(""), vec![]).name(), "");
    }

    #[tokio::test]
    async fn no_warning_when_every_tool_is_executable() {
        let c = connector(
            None,
            vec![("a", tool(None, object_schema(json!({})), true))],
        );
        c.describe().await.expect("describe");
        c.get_type_script_types().await.expect("types");
        assert!(warnings(&c).is_empty());
    }

    #[tokio::test]
    async fn a_second_describe_or_type_generation_does_not_warn_again() {
        let c = connector(
            None,
            vec![
                ("a", tool(None, object_schema(json!({})), true)),
                ("b", tool(None, object_schema(json!({})), false)),
            ],
        );
        c.describe().await.expect("describe");
        c.get_type_script_types().await.expect("types");
        c.get_type_script_types().await.expect("types");
        c.describe().await.expect("describe");
        let warned = warnings(&c);
        assert_eq!(warned.len(), 1);
        assert_eq!(
            warned[0],
            "[codemode] ToolSetConnector \"tools\" skipped tools without an execute function (client-side or provider-executed): b. They are not callable from sandboxed code."
        );
    }

    #[tokio::test]
    async fn the_connector_works_as_a_dyn_codemode_connector() {
        let connector: Arc<dyn CodemodeConnector> = Arc::new(connector(
            Some("x"),
            vec![("a", tool(None, Value::Null, true))],
        ));
        assert_eq!(connector.name(), "x");
        assert_eq!(
            connector.execute_tool("a", None, None).await,
            Ok(json!("ok"))
        );
    }
}
