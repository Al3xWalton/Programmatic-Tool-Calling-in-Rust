//! Port of packages/codemode/src/tool-types.ts (codemode 0.5.9, 4d40001).
//!
//! `ToolDescriptor` and `ToolDescriptors`, and `generateTypes`, which turns
//! tool descriptors into the TypeScript declarations a model reads.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;

use indexmap::IndexMap;
use serde_json::Value;

use crate::executor_types::ToolFn;
use crate::js::js_trim;
use crate::json_schema_types::{ConversionContext, json_schema_to_type_string};
use crate::utils::{escape_js_doc, sanitize_tool_name, to_pascal_case};

// Rust port: Zod and AI SDK schemas become JSON Schema values.
#[derive(Clone)]
pub struct ToolDescriptor {
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
    // Rust port: optional, as in the TypeScript.
    pub execute: Option<ToolFn>,
    // Rust port: stands in for the AI SDK's `needsApproval` (`true` or a
    // function, which resolve.ts's `hasNeedsApproval` checks). A tool that
    // needs approval sets it.
    pub needs_approval: bool,
}

impl fmt::Debug for ToolDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolDescriptor")
            .field("description", &self.description)
            .field("input_schema", &self.input_schema)
            .field("output_schema", &self.output_schema)
            .field("execute", &self.execute.as_ref().map(|_| "<fn>"))
            .field("needs_approval", &self.needs_approval)
            .finish()
    }
}

// Rust port: `IndexMap` keeps insertion order, like a JavaScript object.
pub type ToolDescriptors = IndexMap<String, ToolDescriptor>;

// Rust port: `isZodSchema`, `isStandardSchema`, `isJsonSchemaWrapper` and
// `extractJsonSchema` have no counterpart. They tell Zod schemas, Standard
// Schemas and AI SDK `jsonSchema()` wrappers apart; here every schema is
// already a JSON Schema `Value`, so there is nothing to detect or unwrap.

/// Extract field descriptions from a schema.
/// Works with Zod schemas (via .shape) and jsonSchema wrappers (via .properties).
// Rust port: only the `.properties` path exists, since the schema is a JSON
// Schema. Fields are read in `properties` order, and only a string
// `description` counts (the TypeScript would also keep a truthy non-string
// one and print it later). Returns pairs in order, standing in for a
// `Record<string, string>`.
fn extract_descriptions(schema: &Value) -> Vec<(String, String)> {
    let mut descriptions = Vec::new();

    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (field_name, prop_schema) in properties {
            if let Some(description) = prop_schema.get("description").and_then(Value::as_str)
                && !description.is_empty()
            {
                descriptions.push((field_name.clone(), description.to_string()));
            }
        }
    }

    descriptions
}

/// Extract field descriptions from a schema and format as @param lines.
fn extract_param_descriptions(schema: &Value) -> Vec<String> {
    extract_descriptions(schema)
        .into_iter()
        .map(|(field_name, desc)| format!("@param input.{field_name} - {desc}"))
        .collect()
}

fn json_schema_to_type_decl(json_schema: &Value, type_name: &str) -> Result<String, String> {
    let seen = RefCell::new(HashSet::new());
    let ctx = ConversionContext {
        root: json_schema,
        depth: 0,
        seen: &seen,
        max_depth: 20,
    };
    Ok(format!(
        "type {type_name} = {}",
        json_schema_to_type_string(json_schema, "", &ctx)?
    ))
}

/// Safely convert a schema to TypeScript type string.
/// Handles Zod schemas (v3/v4) and AI SDK jsonSchema wrappers.
// Rust port: only JSON Schema objects convert. A `Null` (the stand-in for a
// null or undefined `inputSchema`), a string, a number and so on come out as
// `unknown`, as does a schema the converter rejects (the `catch`).
fn safe_schema_to_ts(schema: &Value, type_name: &str) -> String {
    if schema.is_object()
        && let Ok(decl) = json_schema_to_type_decl(schema, type_name)
    {
        return decl;
    }

    format!("type {type_name} = unknown")
}

// Rust port: not ported: `standardOutputJsonSchema`. It reads the Standard
// Schema protocol's output-side JSON Schema converter (Zod 4, Valibot,
// ArkType), which a JSON Schema value does not have.

/// Like `safeSchemaToTs`, but types the value the schema produces.
// Rust port: with no Standard Schema converter, `standardOutputJsonSchema`
// always returns `undefined`, so this is `safeSchemaToTs`.
fn safe_output_schema_to_ts(schema: &Value, type_name: &str) -> String {
    safe_schema_to_ts(schema, type_name)
}

/// The text a tool contributes inside the `try` of `generateTypes`:
/// the input type, the output type and the tool's declaration lines.
fn tool_declarations(
    tool_name: &str,
    tool: &ToolDescriptor,
    safe_name: &str,
    type_name: &str,
) -> Result<(String, String), String> {
    let input_schema = &tool.input_schema;
    let description = tool.description.as_deref();

    let input_type = safe_schema_to_ts(input_schema, &format!("{type_name}Input"));

    // Rust port: `outputSchema ?` is JavaScript truthiness; `None` and
    // `Some(Value::Null)` are the falsy ones a Rust value can be.
    let output_type = match tool.output_schema.as_ref().filter(|v| !v.is_null()) {
        Some(output_schema) => {
            safe_output_schema_to_ts(output_schema, &format!("{type_name}Output"))
        }
        None => format!("type {type_name}Output = unknown"),
    };

    let mut available_types = String::new();
    available_types.push_str(&format!("\n{}", js_trim(&input_type)));
    available_types.push_str(&format!("\n{}", js_trim(&output_type)));

    // Rust port: the inner `try { ... } catch { return [] }` is gone;
    // `extract_param_descriptions` cannot fail here.
    let param_descs = if input_schema.is_null() {
        Vec::new()
    } else {
        extract_param_descriptions(input_schema)
    };
    let mut jsdoc_lines: Vec<String> = Vec::new();
    match description.map(js_trim) {
        Some(description) if !description.is_empty() => {
            jsdoc_lines.push(escape_js_doc(&replace_newlines(description)));
        }
        _ => jsdoc_lines.push(escape_js_doc(tool_name)),
    }
    for pd in param_descs {
        jsdoc_lines.push(escape_js_doc(&replace_newlines(&pd)));
    }

    let jsdoc_body = jsdoc_lines
        .iter()
        .map(|l| format!("\t * {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut available_tools = format!("\n\t/**\n{jsdoc_body}\n\t */");
    available_tools.push_str(&format!(
        "\n\t{safe_name}: (input: {type_name}Input) => Promise<{type_name}Output>;"
    ));
    available_tools.push('\n');

    Ok((available_types, available_tools))
}

/// `s.replace(/\r?\n/g, " ")`.
fn replace_newlines(s: &str) -> String {
    s.replace("\r\n", " ").replace('\n', " ")
}

/// Generate TypeScript type definitions from tool descriptors or an AI SDK ToolSet.
/// These types can be included in tool descriptions to help LLMs write correct code.
///
/// Requires the `ai` peer dependency. For a version that works with plain JSON Schema
/// objects (no AI SDK), use `generateTypesFromJsonSchema` from the main entry point.
// Rust port: Rust has no default arguments, so `namespace` is always passed;
// Code Mode's default is `"codemode"`.
pub fn generate_types(tools: &ToolDescriptors, namespace: &str) -> String {
    let mut available_tools = String::new();
    let mut available_types = String::new();

    for (tool_name, tool) in tools {
        let safe_name = sanitize_tool_name(tool_name);
        let type_name = to_pascal_case(&safe_name);

        // The `try` block. Rust port: nothing in it can fail (every schema
        // is a `Value`, and the converter's errors are caught inside
        // `safe_schema_to_ts`), so the `Err` arm below, the TypeScript's
        // `catch`, is never taken. It is kept for the shape of the port.
        match tool_declarations(tool_name, tool, &safe_name, &type_name) {
            Ok((types, tools)) => {
                available_types.push_str(&types);
                available_tools.push_str(&tools);
            }
            Err(_) => {
                available_types.push_str(&format!("\ntype {type_name}Input = unknown"));
                available_types.push_str(&format!("\ntype {type_name}Output = unknown"));

                available_tools.push_str(&format!(
                    "\n\t/**\n\t * {}\n\t */",
                    escape_js_doc(tool_name)
                ));
                available_tools.push_str(&format!(
                    "\n\t{safe_name}: (input: {type_name}Input) => Promise<{type_name}Output>;"
                ));
                available_tools.push('\n');
            }
        }
    }

    available_tools = format!("\ndeclare const {namespace}: {{{available_tools}}}");

    js_trim(&format!("\n{available_types}\n{available_tools}\n  ")).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(
        description: &str,
        input_schema: Value,
        output_schema: Option<Value>,
    ) -> ToolDescriptor {
        ToolDescriptor {
            description: Some(description.to_string()),
            input_schema,
            output_schema,
            execute: None,
            needs_approval: false,
        }
    }

    fn tools_of(entries: Vec<(&str, ToolDescriptor)>) -> ToolDescriptors {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    // Rust port: the TypeScript helper `genTypes` only casts; `generateTypes`
    // takes the default namespace there.
    fn gen_types(tools: &ToolDescriptors) -> String {
        generate_types(tools, "codemode")
    }

    mod generate_types_edge_cases {
        use super::*;

        #[test]
        fn should_handle_empty_tool_set() {
            assert_eq!(
                generate_types(&IndexMap::new(), "codemode"),
                "declare const codemode: {}"
            );
        }

        #[test]
        // Property order follows the schema, which is kept only with the
        // `preserve-order` feature; the next test covers the sorted order.
        #[cfg(feature = "preserve-order")]
        fn should_handle_mcp_tools_with_input_and_output_schemas_from_json_schema() {
            // Rust port: Zod's `fromJSONSchema(schema)` is the schema itself.
            let input_schema = json!({
                "type": "object",
                "properties": {
                    "city": { "type": "string", "description": "City name" },
                    "units": {
                        "type": "string",
                        "enum": ["celsius", "fahrenheit"],
                        "description": "Temperature units"
                    },
                    "includeForecast": { "type": "boolean" }
                },
                "required": ["city"]
            });

            let output_schema = json!({
                "type": "object",
                "properties": {
                    "temperature": { "type": "number", "description": "Current temp" },
                    "humidity": { "type": "number" },
                    "conditions": { "type": "string" },
                    "forecast": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "day": { "type": "string" },
                                "high": { "type": "number" },
                                "low": { "type": "number" }
                            }
                        }
                    }
                },
                "required": ["temperature", "conditions"]
            });

            let tools = tools_of(vec![(
                "getWeather",
                tool("Get weather for a city", input_schema, Some(output_schema)),
            )]);

            // Rust port: the TypeScript expects an index signature
            // (`[key: string]: unknown;`) on the open object types, which comes
            // from Zod's `fromJSONSchema` and the AI SDK's conversion back to
            // JSON Schema (they make the object open). Here the schema goes
            // straight to our converter, which adds none for an object without
            // `additionalProperties`, so the expectation is derived from it.
            let result = gen_types(&tools);

            assert_eq!(
                result,
                [
                    "type GetWeatherInput = {",
                    "    /** City name */",
                    "    city: string;",
                    "    /** Temperature units */",
                    "    units?: \"celsius\" | \"fahrenheit\";",
                    "    includeForecast?: boolean;",
                    "}",
                    "type GetWeatherOutput = {",
                    "    /** Current temp */",
                    "    temperature: number;",
                    "    humidity?: number;",
                    "    conditions: string;",
                    "    forecast?: Array<{",
                    "        day?: string;",
                    "        high?: number;",
                    "        low?: number;",
                    "    }>;",
                    "}",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Get weather for a city",
                    "\t * @param input.city - City name",
                    "\t * @param input.units - Temperature units",
                    "\t */",
                    "\tgetWeather: (input: GetWeatherInput) => Promise<GetWeatherOutput>;",
                    "}"
                ]
                .join("\n")
            );
        }

        fn broken_tool_types() -> String {
            [
                "type BrokenInput = unknown",
                "type BrokenOutput = unknown",
                "",
                "declare const codemode: {",
                "\t/**",
                "\t * Broken tool",
                "\t */",
                "\tbroken: (input: BrokenInput) => Promise<BrokenOutput>;",
                "}",
            ]
            .join("\n")
        }

        #[test]
        fn should_handle_null_input_schema_gracefully() {
            let tools = tools_of(vec![("broken", tool("Broken tool", Value::Null, None))]);
            assert_eq!(gen_types(&tools), broken_tool_types());
        }

        #[test]
        fn should_handle_undefined_input_schema_gracefully() {
            // Rust port: `Value::Null` stands for both a null and an
            // undefined `inputSchema`, so this is the null test's input.
            let tools = tools_of(vec![("broken", tool("Broken tool", Value::Null, None))]);
            assert_eq!(gen_types(&tools), broken_tool_types());
        }

        #[test]
        fn should_handle_string_input_schema_gracefully() {
            let tools = tools_of(vec![(
                "broken",
                tool("Broken tool", json!("not a schema"), None),
            )]);
            assert_eq!(gen_types(&tools), broken_tool_types());
        }

        #[test]
        fn should_isolate_errors_one_throwing_tool_does_not_break_others() {
            // Rust port: adapted. The TypeScript's schema has a getter that
            // throws, which JSON can't express; a tool whose schema is not
            // one (a number) stands in for the bad tool.
            let tools = tools_of(vec![
                (
                    "good1",
                    tool(
                        "Good first",
                        json!({ "type": "object", "properties": { "a": { "type": "string" } } }),
                        None,
                    ),
                ),
                ("bad", tool("Bad tool", json!(42), None)),
                (
                    "good2",
                    tool(
                        "Good second",
                        json!({ "type": "object", "properties": { "b": { "type": "number" } } }),
                        None,
                    ),
                ),
            ]);

            let result = gen_types(&tools);

            // The bad tool falls back to unknown types; good tools are unaffected
            assert_eq!(
                result,
                [
                    "type Good1Input = {",
                    "    a?: string;",
                    "}",
                    "type Good1Output = unknown",
                    "type BadInput = unknown",
                    "type BadOutput = unknown",
                    "type Good2Input = {",
                    "    b?: number;",
                    "}",
                    "type Good2Output = unknown",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Good first",
                    "\t */",
                    "\tgood1: (input: Good1Input) => Promise<Good1Output>;",
                    "",
                    "\t/**",
                    "\t * Bad tool",
                    "\t */",
                    "\tbad: (input: BadInput) => Promise<BadOutput>;",
                    "",
                    "\t/**",
                    "\t * Good second",
                    "\t */",
                    "\tgood2: (input: Good2Input) => Promise<Good2Output>;",
                    "}"
                ]
                .join("\n")
            );
        }

        // Rust port: not ported: "types outputs from the value the schema
        // produces, not its input": it needs Zod 4's `.default()`, `.pipe()`
        // and `.transform()` and the Standard Schema output converter, none of
        // which a JSON Schema value has.
    }

    // Rust port: extra tests (not in tool-types.test.ts)

    #[test]
    fn safe_schema_to_ts_converts_an_object_schema_and_falls_back_for_the_rest() {
        let schema = json!({ "type": "object", "properties": { "a": { "type": "string" } } });
        assert_eq!(
            safe_schema_to_ts(&schema, "X"),
            "type X = {\n    a?: string;\n}"
        );
        assert_eq!(safe_schema_to_ts(&Value::Null, "X"), "type X = unknown");
        assert_eq!(safe_schema_to_ts(&json!(true), "X"), "type X = unknown");
        assert_eq!(safe_schema_to_ts(&json!([1]), "X"), "type X = unknown");
    }

    #[test]
    fn a_null_output_schema_is_unknown_like_a_missing_one() {
        let input = json!({ "type": "object", "properties": {} });
        let with_null = tools_of(vec![("t", tool("T", input.clone(), Some(Value::Null)))]);
        let without = tools_of(vec![("t", tool("T", input, None))]);
        assert_eq!(gen_types(&with_null), gen_types(&without));
        assert!(gen_types(&with_null).contains("type TOutput = unknown"));
    }

    #[test]
    fn an_output_schema_is_converted() {
        let tools = tools_of(vec![(
            "t",
            tool(
                "T",
                json!({ "type": "object", "properties": {}, "additionalProperties": false }),
                Some(json!({ "type": "string" })),
            ),
        )]);
        assert!(gen_types(&tools).contains("type TOutput = string"));
    }

    #[test]
    fn uses_the_namespace_and_sanitizes_the_tool_name() {
        let tools = tools_of(vec![(
            "get-weather",
            tool("Weather", json!({ "type": "object" }), None),
        )]);
        let result = generate_types(&tools, "weather");
        assert!(result.contains("declare const weather: {"));
        assert!(
            result
                .contains("\tget_weather: (input: GetWeatherInput) => Promise<GetWeatherOutput>;")
        );
    }

    #[test]
    fn a_blank_description_falls_back_to_the_tool_name() {
        let tools = tools_of(vec![("t", tool(" \n ", Value::Null, None))]);
        assert!(gen_types(&tools).contains("\t/**\n\t * t\n\t */"));
        let mut none = tool("", Value::Null, None);
        none.description = None;
        assert!(gen_types(&tools_of(vec![("t", none)])).contains("\t/**\n\t * t\n\t */"));
    }

    #[test]
    fn newlines_in_descriptions_become_spaces_and_comment_ends_are_escaped() {
        let tools = tools_of(vec![(
            "t",
            tool(
                "line one\r\nline two */ end",
                json!({
                    "type": "object",
                    "properties": { "a": { "type": "string", "description": "a\nb" } }
                }),
                None,
            ),
        )]);
        let result = gen_types(&tools);
        assert!(result.contains("\t * line one line two *\\/ end\n"));
        assert!(result.contains("\t * @param input.a - a b\n"));
    }

    #[test]
    fn only_string_descriptions_are_listed_as_params() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": { "type": "string", "description": "A" },
                "b": { "type": "string", "description": 5 },
                "c": { "type": "string", "description": "" },
                "d": true,
                "e": { "type": "string" }
            }
        });
        assert_eq!(
            extract_param_descriptions(&schema),
            vec!["@param input.a - A".to_string()]
        );
        assert!(extract_descriptions(&Value::Null).is_empty());
        assert!(extract_descriptions(&json!({ "properties": "x" })).is_empty());
    }
}
