//! Port of packages/codemode/src/json-schema-types.ts (codemode 0.5.9, 4d40001).
//!
//! The converter half: JSON Schema to TypeScript type strings, with no
//! dependency on zod. It works on plain JSON Schema objects, the kind you get
//! from MCP tool definitions or OpenAPI specs.
//!
//! Rust port: a `JSONSchema7Definition` is a `&serde_json::Value` (an object or
//! a boolean; any other value is read as JavaScript would read it).
//!
//! Rust port: where the TypeScript throws a `TypeError` (a keyword with the
//! wrong type, a `null` schema), the converters return `Err`. The caller only
//! checks that it failed, so the messages are short and never shown.
//!
//! Rust port: JavaScript lists integer-like property names first, in ascending
//! order; `serde_json::Map` keeps insertion order. The two differ only for
//! schemas that have such property names, and the emitted property order
//! follows the map's.

use std::cell::RefCell;
use std::collections::HashSet;

use indexmap::IndexMap;
use serde_json::Value;

use crate::js::{js_trim, json_stringify, number_to_string};
use crate::utils::{
    escape_js_doc, escape_string_literal, quote_prop, sanitize_tool_name, to_pascal_case,
};

/// The state threaded through a conversion.
///
/// Rust port: in JavaScript `{ ...ctx, depth: ctx.depth + 1 }` copies the
/// reference to the same `seen` Set, so every level shares one set and a
/// `seen.delete(schema)` on the way out is visible to all. A shared
/// `&RefCell<HashSet<usize>>` reproduces that. Identity is object identity: the
/// set holds the schema's address, which is stable because every schema reached
/// is borrowed from the same root.
#[derive(Clone, Copy)]
pub struct ConversionContext<'a> {
    pub root: &'a Value,
    pub depth: usize,
    pub seen: &'a RefCell<HashSet<usize>>,
    pub max_depth: usize,
}

/// JavaScript truthiness of a JSON value: `false`, `null`, `0`, `-0` and `""`
/// are falsy; arrays and objects are truthy even when empty.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `schema[name]`: a keyword of an object schema. Any other value has no such
/// property (`undefined`) as far as the keywords here are concerned.
fn kw<'v>(schema: &'v Value, name: &str) -> Option<&'v Value> {
    schema.as_object()?.get(name)
}

/// `kw`, but `None` for an `undefined` or falsy keyword (`if (schema.name)`).
fn kw_truthy<'v>(schema: &'v Value, name: &str) -> Option<&'v Value> {
    kw(schema, name).filter(|v| truthy(v))
}

/// Reading a property of `null` throws a `TypeError` in JavaScript.
fn read<'v>(schema: &'v Value, name: &str) -> Result<Option<&'v Value>, String> {
    if schema.is_null() {
        return Err(format!("Cannot read properties of null (reading '{name}')"));
    }
    Ok(kw(schema, name))
}

/// `Array.prototype.map` on a value that is not an array throws.
fn expect_array<'v>(value: &'v Value, what: &str) -> Result<&'v Vec<Value>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("{what} is not a function"))
}

/// An array index as `(arr)["0"]` sees it: canonical decimal, no sign or
/// leading zeros.
fn canonical_index(segment: &str) -> Option<usize> {
    segment
        .parse::<usize>()
        .ok()
        .filter(|i| i.to_string() == segment)
}

/// Resolve an internal JSON Pointer $ref (e.g. #/definitions/Foo) against the root schema.
/// Returns null for external URLs or unresolvable paths.
fn resolve_ref<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    // "#" is a valid self-reference to the root schema
    if reference == "#" {
        return Some(root);
    }

    let path = reference.strip_prefix("#/")?;

    let mut current = root;
    for segment in path.split('/') {
        let segment = segment.replace("~1", "/").replace("~0", "~");
        // Rust port: `current[seg]` on an array indexes it by the string.
        current = match current {
            Value::Object(map) => map.get(&segment)?,
            Value::Array(items) => items.get(canonical_index(&segment)?)?,
            _ => return None,
        };
    }

    // Allow both object schemas and boolean schemas (true = any, false = never)
    match current {
        Value::Bool(_) | Value::Object(_) | Value::Array(_) => Some(current),
        _ => None,
    }
}

/// Apply OpenAPI 3.0 `nullable: true` to a type result.
fn apply_nullable(result: String, schema: &Value) -> String {
    if result != "unknown"
        && result != "never"
        && kw(schema, "nullable") == Some(&Value::Bool(true))
    {
        return format!("{result} | null");
    }
    result
}

/// Report whether a generated type has a `|` outside brackets, strings and
/// comments. Such a type needs parentheses inside an intersection.
fn has_top_level_union(type_string: &str) -> bool {
    // Rust port: the TypeScript scans UTF-16 units; every character looked at
    // here is ASCII, so scanning bytes gives the same answer (a byte of a
    // multi-byte character never equals one of them).
    let bytes = type_string.as_bytes();
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
        } else if ch == b'/' && bytes.get(i + 1) == Some(&b'*') {
            // `i + 1` is in range, so `i + 2` is at most the length and a
            // character boundary.
            match type_string[i + 2..].find("*/") {
                None => return false,
                Some(found) => i = i + 2 + found + 1,
            }
        } else if matches!(ch, b'{' | b'[' | b'(' | b'<') {
            depth += 1;
        } else if matches!(ch, b'}' | b']' | b')' | b'>') {
            depth -= 1;
        } else if ch == b'|' && depth == 0 {
            return true;
        }
        i += 1;
    }
    false
}

/// Convert the array keywords of a schema. Does not apply `nullable`.
fn array_type_string(
    schema: &Value,
    indent: &str,
    ctx: &ConversionContext,
) -> Result<String, String> {
    // Tuple support: prefixItems (JSON Schema 2020-12)
    if let Some(Value::Array(prefix_items)) = kw(schema, "prefixItems") {
        let types = prefix_items
            .iter()
            .map(|s| json_schema_to_type_string(s, indent, ctx))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(format!("[{}]", types.join(", ")));
    }

    // Tuple support: items as array (draft-07)
    if let Some(Value::Array(items)) = kw(schema, "items") {
        let types = items
            .iter()
            .map(|s| json_schema_to_type_string(s, indent, ctx))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(format!("[{}]", types.join(", ")));
    }

    if let Some(items) = kw_truthy(schema, "items") {
        // Array<T>, not T[]: `[]` binds tighter than `|` and `&`, so a union or
        // intersection item type would otherwise leak out of the array.
        return Ok(format!(
            "Array<{}>",
            json_schema_to_type_string(items, indent, ctx)?
        ));
    }
    Ok("unknown[]".to_string())
}

/// A schema standing for each character of a string `properties` (see
/// `object_type_string`): a string schema converts to `unknown`.
static CHARACTER_SCHEMA: Value = Value::String(String::new());

/// `Object.entries(value)` for a truthy value.
// Rust port: `Object.entries` also accepts an array (index keys) and a string
// (one entry per UTF-16 unit, whose value is a one-character string, that is a
// schema converting to `unknown`); a number or `true` has none.
fn object_entries(properties: &Value) -> Vec<(String, &Value)> {
    match properties {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        Value::String(s) => (0..s.encode_utf16().count())
            .map(|i| (i.to_string(), &CHARACTER_SCHEMA))
            .collect(),
        _ => Vec::new(),
    }
}

/// `desc.replace(/\r?\n/g, " ")`. A lone `\r` is kept.
fn replace_newlines(text: &str) -> String {
    text.replace("\r\n", " ").replace('\n', " ")
}

/// Convert the object keywords of a schema. Does not apply `nullable`.
fn object_type_string(
    schema: &Value,
    indent: &str,
    next_ctx: &ConversionContext,
) -> Result<String, String> {
    // `schema.properties || {}`, then `Object.entries(props)`.
    let entries = kw_truthy(schema, "properties").map_or_else(Vec::new, object_entries);

    // `new Set(schema.required || [])`: an array gives its members, a string
    // gives its characters, and any other truthy value is not iterable.
    let required: HashSet<&str> = match kw_truthy(schema, "required") {
        None => HashSet::new(),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(s)) => s
            .char_indices()
            .map(|(i, c)| &s[i..i + c.len_utf8()])
            .collect(),
        Some(_) => return Err("object is not iterable".to_string()),
    };
    let mut lines: Vec<String> = Vec::new();

    for (prop_name, prop_schema) in entries {
        if let Value::Bool(allowed) = prop_schema {
            let bool_type = if *allowed { "unknown" } else { "never" };
            let optional_mark = if required.contains(prop_name.as_str()) {
                ""
            } else {
                "?"
            };
            lines.push(format!(
                "{indent}    {}{optional_mark}: {bool_type};",
                quote_prop(&prop_name)
            ));
            continue;
        }

        let is_required = required.contains(prop_name.as_str());
        let prop_type =
            json_schema_to_type_string(prop_schema, &format!("{indent}    "), next_ctx)?;
        let desc = read(prop_schema, "description")?.filter(|v| truthy(v));
        let format = read(prop_schema, "format")?.filter(|v| truthy(v));

        if desc.is_some() || format.is_some() {
            let desc_text = match desc {
                Some(d) => {
                    let text = d
                        .as_str()
                        .ok_or_else(|| "desc.replace is not a function".to_string())?;
                    Some(escape_js_doc(&replace_newlines(text)))
                }
                None => None,
            };
            let format_tag = match format {
                Some(f) => {
                    let text = f
                        .as_str()
                        .ok_or_else(|| "text.replace is not a function".to_string())?;
                    Some(format!("@format {}", escape_js_doc(text)))
                }
                None => None,
            };

            match (&desc_text, &format_tag) {
                (Some(desc_text), Some(format_tag)) => {
                    lines.push(format!("{indent}    /**"));
                    lines.push(format!("{indent}     * {desc_text}"));
                    lines.push(format!("{indent}     * {format_tag}"));
                    lines.push(format!("{indent}     */"));
                }
                (Some(only), None) | (None, Some(only)) => {
                    lines.push(format!("{indent}    /** {only} */"));
                }
                (None, None) => {}
            }
        }

        let quoted_name = quote_prop(&prop_name);
        let optional_mark = if is_required { "" } else { "?" };
        lines.push(format!(
            "{indent}    {quoted_name}{optional_mark}: {prop_type};"
        ));
    }

    // Handle additionalProperties
    let additional = kw(schema, "additionalProperties");
    if let Some(additional) = additional.filter(|v| truthy(v)) {
        let value_type = if *additional == Value::Bool(true) {
            "unknown".to_string()
        } else {
            json_schema_to_type_string(additional, &format!("{indent}    "), next_ctx)?
        };
        lines.push(format!("{indent}    [key: string]: {value_type};"));
    }

    if lines.is_empty() {
        if additional == Some(&Value::Bool(false)) {
            return Ok("{}".to_string());
        }
        return Ok("Record<string, unknown>".to_string());
    }

    Ok(format!("{{\n{}\n{indent}}}", lines.join("\n")))
}

/// Convert a schema as if its `type` were the single type `type`.
/// Does not apply `nullable`.
fn single_type_string(
    type_name: Option<&str>,
    schema: &Value,
    indent: &str,
    ctx: &ConversionContext,
) -> Result<String, String> {
    match type_name {
        Some("string") => return Ok("string".to_string()),
        Some("number" | "integer") => return Ok("number".to_string()),
        Some("boolean") => return Ok("boolean".to_string()),
        Some("null") => return Ok("null".to_string()),
        Some("array") => return array_type_string(schema, indent, ctx),
        _ => {}
    }
    if type_name == Some("object") || kw_truthy(schema, "properties").is_some() {
        return object_type_string(schema, indent, ctx);
    }
    Ok("unknown".to_string())
}

/// The type of an `enum` member or a `const` value.
fn literal_type_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::String(s) => format!("\"{}\"", escape_string_literal(s)),
        Value::Array(_) | Value::Object(_) => json_stringify(value),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
    }
}

/// Convert a JSON Schema to a TypeScript type string.
/// This is a direct conversion without going through Zod.
pub fn json_schema_to_type_string(
    schema: &Value,
    indent: &str,
    ctx: &ConversionContext,
) -> Result<String, String> {
    // Handle boolean schemas
    if let Value::Bool(allowed) = schema {
        return Ok(if *allowed { "unknown" } else { "never" }.to_string());
    }

    // Depth guard
    if ctx.depth >= ctx.max_depth {
        return Ok("unknown".to_string());
    }

    // Circular reference guard
    let key = std::ptr::from_ref(schema) as usize;
    if ctx.seen.borrow().contains(&key) {
        return Ok("unknown".to_string());
    }

    ctx.seen.borrow_mut().insert(key);
    let next_ctx = ConversionContext {
        depth: ctx.depth + 1,
        ..*ctx
    };

    let result = convert_schema(schema, indent, ctx, &next_ctx);
    // `finally`: runs on every exit, errors included.
    ctx.seen.borrow_mut().remove(&key);
    result
}

/// The body of the `try` block of `jsonSchemaToTypeString`.
fn convert_schema(
    schema: &Value,
    indent: &str,
    ctx: &ConversionContext,
    next_ctx: &ConversionContext,
) -> Result<String, String> {
    // Handle $ref
    if let Some(reference) = read(schema, "$ref")?.filter(|v| truthy(v)) {
        let reference = reference
            .as_str()
            .ok_or_else(|| "ref.startsWith is not a function".to_string())?;
        let resolved = resolve_ref(reference, ctx.root).filter(|v| truthy(v));
        let Some(resolved) = resolved else {
            return Ok("unknown".to_string());
        };
        return Ok(apply_nullable(
            json_schema_to_type_string(resolved, indent, next_ctx)?,
            schema,
        ));
    }

    // Handle anyOf/oneOf (union types)
    for keyword in ["anyOf", "oneOf"] {
        if let Some(members) = kw_truthy(schema, keyword) {
            let types = expect_array(members, "map")?
                .iter()
                .map(|s| json_schema_to_type_string(s, indent, next_ctx))
                .collect::<Result<Vec<_>, _>>()?;
            if types.is_empty() {
                return Ok("never".to_string());
            }
            return Ok(apply_nullable(types.join(" | "), schema));
        }
    }

    // Handle allOf (intersection types)
    if let Some(members) = kw_truthy(schema, "allOf") {
        // `&` binds tighter than `|`, so a union member needs parentheses.
        let mut types = Vec::new();
        for s in expect_array(members, "map")? {
            let member = json_schema_to_type_string(s, indent, next_ctx)?;
            types.push(if has_top_level_union(&member) {
                format!("({member})")
            } else {
                member
            });
        }
        if types.is_empty() {
            return Ok("unknown".to_string());
        }
        return Ok(apply_nullable(types.join(" & "), schema));
    }

    // Handle enum
    if let Some(members) = kw_truthy(schema, "enum") {
        // Rust port: a truthy non-array `enum` has no `map` (or a length that
        // is not 0), so it throws either way.
        let members = expect_array(members, "map")?;
        if members.is_empty() {
            return Ok("never".to_string());
        }
        let result = members
            .iter()
            .map(literal_type_string)
            .collect::<Vec<_>>()
            .join(" | ");
        return Ok(apply_nullable(result, schema));
    }

    // Handle const
    if let Some(value) = kw(schema, "const") {
        return Ok(apply_nullable(literal_type_string(value), schema));
    }

    // Handle type
    let type_value = kw(schema, "type");

    // Array of types (e.g., ["string", "null"]). Each member reads the
    // schema's own keywords, so ["array", "null"] keeps `items` and
    // ["object", "null"] keeps `properties`.
    if let Some(Value::Array(type_members)) = type_value {
        // `new Set(...)` keeps first-seen order.
        let mut types: Vec<String> = Vec::new();
        for t in type_members {
            let converted = single_type_string(t.as_str(), schema, indent, next_ctx)?;
            if !types.contains(&converted) {
                types.push(converted);
            }
        }
        if types.is_empty() || types.iter().any(|t| t == "unknown") {
            return Ok("unknown".to_string());
        }
        return Ok(apply_nullable(types.join(" | "), schema));
    }

    // Rust port: a `type` that is not a string never equals one of the names,
    // so it reads like `undefined`.
    let type_name = type_value.and_then(Value::as_str);
    if type_name == Some("null") {
        return Ok("null".to_string());
    }
    Ok(apply_nullable(
        single_type_string(type_name, schema, indent, next_ctx)?,
        schema,
    ))
}

/// Convert a JSON Schema to a TypeScript type declaration.
pub fn json_schema_to_type(schema: &Value, type_name: &str) -> Result<String, String> {
    let seen = RefCell::new(HashSet::new());
    let ctx = ConversionContext {
        root: schema,
        depth: 0,
        seen: &seen,
        max_depth: 20,
    };
    let type_body = json_schema_to_type_string(schema, "", &ctx)?;
    Ok(format!("type {type_name} = {type_body}"))
}

/// `String(value)` as a template literal formats it.
pub(crate) fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // `Array.prototype.toString` joins with "," and prints `null` as "".
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_to_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// Extract field descriptions from a JSON Schema's properties.
// Rust port: the TypeScript returns a `Record<string, string>`; this is a list
// of pairs in `Object.entries` order. A `description` that is not a string is
// kept as is by the TypeScript and formatted by a template literal later, so
// it is formatted here with `js_to_string`. Nothing here can throw: only an
// object has keywords to read (`typeof propSchema === "object"`), and a
// `__proto__` field name does not become an own key of a plain object.
fn extract_json_schema_descriptions(schema: &Value) -> Vec<(String, String)> {
    let mut descriptions = Vec::new();
    if let Some(properties) = kw_truthy(schema, "properties") {
        for (field_name, prop_schema) in object_entries(properties) {
            if let Some(description) = kw_truthy(prop_schema, "description")
                && field_name != "__proto__"
            {
                descriptions.push((field_name, js_to_string(description)));
            }
        }
    }
    descriptions
}

/// A tool descriptor using plain JSON Schema (no Zod or AI SDK dependency).
#[derive(Debug, Clone, PartialEq)]
pub struct JsonSchemaToolDescriptor {
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

// Rust port: a `Record` keeps insertion order, as an `IndexMap` does (JavaScript
// lists integer-like names first, as noted at the top of this module).
pub type JsonSchemaToolDescriptors = IndexMap<String, JsonSchemaToolDescriptor>;

/// Generate TypeScript type definitions from tool descriptors with JSON Schema.
/// This function has NO dependency on the AI SDK or Zod — it works purely with
/// JSON Schema objects.
///
/// Use this when you have raw JSON Schema (e.g. from OpenAPI specs, MCP tool
/// definitions, etc.) and don't need the AI SDK.
pub fn generate_types_from_json_schema(tools: &JsonSchemaToolDescriptors) -> String {
    let mut available_tools = String::new();
    let mut available_types = String::new();

    for (tool_name, tool) in tools {
        let safe_name = sanitize_tool_name(tool_name);
        let type_name = to_pascal_case(&safe_name);

        // The `try` block. Rust port: the TypeScript's `catch` also covers the
        // later string work, but that cannot throw here (`description` is a
        // string), so only the conversions are fallible.
        let converted = json_schema_to_type(&tool.input_schema, &format!("{type_name}Input"))
            .and_then(|input_type| {
                let output_type = match tool.output_schema.as_ref().filter(|v| truthy(v)) {
                    Some(output_schema) => {
                        json_schema_to_type(output_schema, &format!("{type_name}Output"))?
                    }
                    None => format!("type {type_name}Output = unknown"),
                };
                Ok((input_type, output_type))
            });

        match converted {
            Ok((input_type, output_type)) => {
                available_types.push_str(&format!("\n{}", js_trim(&input_type)));
                available_types.push_str(&format!("\n{}", js_trim(&output_type)));

                let param_lines = extract_json_schema_descriptions(&tool.input_schema)
                    .into_iter()
                    .map(|(field_name, desc)| format!("@param input.{field_name} - {desc}"));
                let mut jsdoc_lines: Vec<String> = Vec::new();
                match tool.description.as_deref().map(js_trim) {
                    Some(description) if !description.is_empty() => {
                        jsdoc_lines.push(escape_js_doc(&replace_newlines(description)));
                    }
                    _ => jsdoc_lines.push(escape_js_doc(tool_name)),
                }
                for pd in param_lines {
                    jsdoc_lines.push(escape_js_doc(&replace_newlines(&pd)));
                }

                let jsdoc_body = jsdoc_lines
                    .iter()
                    .map(|l| format!("\t * {l}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                available_tools.push_str(&format!("\n\t/**\n{jsdoc_body}\n\t */"));
                available_tools.push_str(&format!(
                    "\n\t{safe_name}: (input: {type_name}Input) => Promise<{type_name}Output>;"
                ));
                available_tools.push('\n');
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

    let available_tools = format!("\ndeclare const codemode: {{{available_tools}}}");

    js_trim(&format!("\n{available_types}\n{available_tools}\n  ")).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn convert(schema: Value, name: &str) -> String {
        json_schema_to_type(&schema, name).unwrap()
    }

    mod json_schema_to_type {
        use super::*;

        #[test]
        fn converts_a_simple_object_with_required_and_optional_fields() {
            let result = convert(
                json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "age": { "type": "number" }
                    },
                    "required": ["name"]
                }),
                "UserInput",
            );

            // Property order follows the schema with the `preserve-order`
            // feature, and is sorted by name without it.
            let (first, second) = if cfg!(feature = "preserve-order") {
                ("    name: string;", "    age?: number;")
            } else {
                ("    age?: number;", "    name: string;")
            };
            assert_eq!(
                result,
                ["type UserInput = {", first, second, "}"].join("\n")
            );
        }

        #[test]
        fn converts_string_enums() {
            let result = convert(
                json!({
                    "type": "object",
                    "properties": {
                        "status": { "type": "string", "enum": ["active", "inactive", "pending"] }
                    }
                }),
                "StatusInput",
            );

            assert_eq!(
                result,
                [
                    "type StatusInput = {",
                    "    status?: \"active\" | \"inactive\" | \"pending\";",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        fn converts_nested_objects() {
            let result = convert(
                json!({
                    "type": "object",
                    "properties": {
                        "address": {
                            "type": "object",
                            "properties": {
                                "street": { "type": "string" },
                                "zip": { "type": "string" }
                            },
                            "required": ["street"]
                        }
                    }
                }),
                "PersonInput",
            );

            assert_eq!(
                result,
                [
                    "type PersonInput = {",
                    "    address?: {",
                    "        street: string;",
                    "        zip?: string;",
                    "    };",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        // Property order follows the schema, which is kept only with the
        // `preserve-order` feature; the next test covers the sorted order.
        #[cfg(feature = "preserve-order")]
        fn converts_arrays_with_typed_items() {
            let result = convert(
                json!({
                    "type": "object",
                    "properties": {
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "scores": { "type": "array", "items": { "type": "number" } }
                    }
                }),
                "DataInput",
            );

            assert_eq!(
                result,
                [
                    "type DataInput = {",
                    "    tags?: Array<string>;",
                    "    scores?: Array<number>;",
                    "}"
                ]
                .join("\n")
            );
        }

        // `it.each` rows of "preserves array item grouping for $name".
        fn check_array_item_grouping(items: Value, expected: &str) {
            assert_eq!(
                convert(json!({ "type": "array", "items": items }), "Items"),
                format!("type Items = Array<{expected}>")
            );
        }

        #[test]
        fn preserves_array_item_grouping_for_type_arrays() {
            check_array_item_grouping(json!({ "type": ["string", "null"] }), "string | null");
        }

        #[test]
        fn preserves_array_item_grouping_for_any_of_unions() {
            check_array_item_grouping(
                json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] }),
                "string | null",
            );
        }

        #[test]
        fn preserves_array_item_grouping_for_one_of_unions() {
            check_array_item_grouping(
                json!({ "oneOf": [{ "type": "string" }, { "type": "number" }] }),
                "string | number",
            );
        }

        #[test]
        fn preserves_array_item_grouping_for_enums() {
            check_array_item_grouping(
                json!({ "enum": ["active", "inactive"] }),
                "\"active\" | \"inactive\"",
            );
        }

        #[test]
        fn preserves_array_item_grouping_for_all_of_intersections() {
            check_array_item_grouping(
                json!({
                    "allOf": [
                        {
                            "type": "object",
                            "properties": { "id": { "type": "string" } },
                            "required": ["id"]
                        },
                        {
                            "type": "object",
                            "properties": { "name": { "type": "string" } },
                            "required": ["name"]
                        }
                    ]
                }),
                "{\n    id: string;\n} & {\n    name: string;\n}",
            );
        }

        #[test]
        fn preserves_nullable_items_resolved_through_a_reference() {
            let result = convert(
                json!({
                    "type": "array",
                    "items": { "$ref": "#/definitions/Item" },
                    "definitions": { "Item": { "type": ["string", "null"] } }
                }),
                "Items",
            );

            assert_eq!(result, "type Items = Array<string | null>");
        }

        #[test]
        fn preserves_open_api_nullable_items_in_a_nullable_array() {
            let schema = json!({
                "type": "array",
                "nullable": true,
                "items": { "type": "string", "nullable": true }
            });

            assert_eq!(
                convert(schema, "Items"),
                "type Items = Array<string | null> | null"
            );
        }

        #[test]
        fn preserves_union_items_in_nested_arrays() {
            let result = convert(
                json!({
                    "type": "array",
                    "items": {
                        "type": "array",
                        "items": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
                    }
                }),
                "Rows",
            );

            assert_eq!(result, "type Rows = Array<Array<string | null>>");
        }

        #[test]
        fn keeps_item_types_when_type_is_an_array_of_types() {
            assert_eq!(
                convert(
                    json!({ "type": ["array", "null"], "items": { "type": "string" } }),
                    "Tags"
                ),
                "type Tags = Array<string> | null"
            );
            assert_eq!(
                convert(
                    json!({ "type": ["string", "array"], "items": { "type": ["number", "null"] } }),
                    "Value"
                ),
                "type Value = string | Array<number | null>"
            );
        }

        #[test]
        fn keeps_properties_when_type_is_an_array_of_types() {
            let result = convert(
                json!({
                    "type": ["object", "null"],
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }),
                "User",
            );

            assert_eq!(
                result,
                ["type User = {", "    id: string;", "} | null"].join("\n")
            );
        }

        #[test]
        fn converts_a_type_array_with_one_entry_duplicates_or_no_entries() {
            assert_eq!(
                convert(json!({ "type": ["string"] }), "A"),
                "type A = string"
            );
            assert_eq!(
                convert(json!({ "type": ["number", "integer"] }), "B"),
                "type B = number"
            );
            assert_eq!(convert(json!({ "type": [] }), "C"), "type C = unknown");
        }

        #[test]
        fn parenthesises_union_members_of_an_intersection() {
            let result = convert(
                json!({
                    "allOf": [
                        { "anyOf": [{ "type": "string" }, { "type": "number" }] },
                        { "enum": ["a", "b"] },
                        { "type": ["boolean", "null"] },
                        { "const": "x|y" },
                        { "type": "array", "items": { "enum": ["a", "b"] } }
                    ]
                }),
                "Mixed",
            );

            assert_eq!(
                result,
                "type Mixed = (string | number) & (\"a\" | \"b\") & (boolean | null) & \"x|y\" & Array<\"a\" | \"b\">"
            );
        }

        #[test]
        fn does_not_mistake_a_pipe_in_an_object_member_for_a_union() {
            let result = convert(
                json!({
                    "allOf": [
                        {
                            "type": "object",
                            "properties": {
                                "kind": { "enum": ["a", "b"], "description": "Either \"a\" | \"b\"" }
                            }
                        },
                        { "type": "object", "properties": { "id": { "type": "string" } } }
                    ]
                }),
                "Both",
            );

            assert_eq!(
                result,
                [
                    "type Both = {",
                    "    /** Either \"a\" | \"b\" */",
                    "    kind?: \"a\" | \"b\";",
                    "} & {",
                    "    id?: string;",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        fn converts_empty_any_of_one_of_and_all_of() {
            assert_eq!(convert(json!({ "anyOf": [] }), "A"), "type A = never");
            assert_eq!(convert(json!({ "oneOf": [] }), "B"), "type B = never");
            assert_eq!(convert(json!({ "allOf": [] }), "C"), "type C = unknown");
        }

        #[test]
        fn converts_a_bare_string_schema() {
            assert_eq!(
                convert(json!({ "type": "string" }), "NameInput"),
                "type NameInput = string"
            );
        }

        #[test]
        fn converts_an_empty_object_schema_to_record_string_unknown() {
            assert_eq!(
                convert(json!({ "type": "object" }), "EmptyInput"),
                "type EmptyInput = Record<string, unknown>"
            );
        }
    }

    fn tool(
        description: Option<&str>,
        input_schema: Value,
        output_schema: Option<Value>,
    ) -> JsonSchemaToolDescriptor {
        JsonSchemaToolDescriptor {
            description: description.map(str::to_string),
            input_schema,
            output_schema,
        }
    }

    fn generate(tools: Vec<(&str, JsonSchemaToolDescriptor)>) -> String {
        let tools: JsonSchemaToolDescriptors = tools
            .into_iter()
            .map(|(name, tool)| (name.to_string(), tool))
            .collect();
        generate_types_from_json_schema(&tools)
    }

    /// One tool with the description "Test" and no output schema.
    fn generate_one(name: &str, input_schema: Value) -> String {
        generate(vec![(name, tool(Some("Test"), input_schema, None))])
    }

    mod generate_types_from_json_schema {
        use super::*;

        #[test]
        fn generates_types_for_a_single_tool_with_descriptions() {
            let result = generate(vec![(
                "getWeather",
                tool(
                    Some("Get weather for a city"),
                    json!({
                        "type": "object",
                        "properties": {
                            "city": { "type": "string", "description": "City name" },
                            "units": { "type": "string", "enum": ["celsius", "fahrenheit"] }
                        },
                        "required": ["city"]
                    }),
                    None,
                ),
            )]);

            assert_eq!(
                result,
                [
                    "type GetWeatherInput = {",
                    "    /** City name */",
                    "    city: string;",
                    "    units?: \"celsius\" | \"fahrenheit\";",
                    "}",
                    "type GetWeatherOutput = unknown",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Get weather for a city",
                    "\t * @param input.city - City name",
                    "\t */",
                    "\tgetWeather: (input: GetWeatherInput) => Promise<GetWeatherOutput>;",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        // Property order follows the schema, which is kept only with the
        // `preserve-order` feature; the next test covers the sorted order.
        #[cfg(feature = "preserve-order")]
        fn generates_types_for_multiple_tools_with_name_sanitization() {
            let result = generate(vec![
                (
                    "search",
                    tool(
                        Some("Search for items"),
                        json!({
                            "type": "object",
                            "properties": {
                                "query": { "type": "string" },
                                "limit": { "type": "number" }
                            },
                            "required": ["query"]
                        }),
                        None,
                    ),
                ),
                (
                    "get-item",
                    tool(
                        Some("Get an item by ID"),
                        json!({
                            "type": "object",
                            "properties": { "id": { "type": "string" } },
                            "required": ["id"]
                        }),
                        None,
                    ),
                ),
            ]);

            assert_eq!(
                result,
                [
                    "type SearchInput = {",
                    "    query: string;",
                    "    limit?: number;",
                    "}",
                    "type SearchOutput = unknown",
                    "type GetItemInput = {",
                    "    id: string;",
                    "}",
                    "type GetItemOutput = unknown",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Search for items",
                    "\t */",
                    "\tsearch: (input: SearchInput) => Promise<SearchOutput>;",
                    "",
                    "\t/**",
                    "\t * Get an item by ID",
                    "\t */",
                    "\tget_item: (input: GetItemInput) => Promise<GetItemOutput>;",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        // Property order follows the schema, which is kept only with the
        // `preserve-order` feature; the next test covers the sorted order.
        #[cfg(feature = "preserve-order")]
        fn generates_typed_output_schemas_when_provided() {
            let result = generate(vec![(
                "getUser",
                tool(
                    Some("Get a user"),
                    json!({
                        "type": "object",
                        "properties": { "id": { "type": "string" } },
                        "required": ["id"]
                    }),
                    Some(json!({
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "email": { "type": "string" }
                        },
                        "required": ["name", "email"]
                    })),
                ),
            )]);

            assert_eq!(
                result,
                [
                    "type GetUserInput = {",
                    "    id: string;",
                    "}",
                    "type GetUserOutput = {",
                    "    name: string;",
                    "    email: string;",
                    "}",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Get a user",
                    "\t */",
                    "\tgetUser: (input: GetUserInput) => Promise<GetUserOutput>;",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        fn preserves_nullable_array_items_in_tool_inputs_and_outputs() {
            let schema = json!({
                "type": "array",
                "items": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
            });
            let result = generate(vec![("echo", tool(None, schema.clone(), Some(schema)))]);

            assert!(result.contains("type EchoInput = Array<string | null>"));
            assert!(result.contains("type EchoOutput = Array<string | null>"));
        }

        #[test]
        fn handles_an_empty_tool_set() {
            assert_eq!(
                generate_types_from_json_schema(&JsonSchemaToolDescriptors::new()),
                "declare const codemode: {}"
            );
        }

        #[test]
        // Property order follows the schema, which is kept only with the
        // `preserve-order` feature; the next test covers the sorted order.
        #[cfg(feature = "preserve-order")]
        fn generates_types_from_mcp_style_tool_definitions() {
            let result = generate(vec![
                (
                    "create_issue",
                    tool(
                        Some("Create a GitHub issue"),
                        json!({
                            "type": "object",
                            "properties": {
                                "owner": { "type": "string", "description": "Repository owner" },
                                "repo": { "type": "string", "description": "Repository name" },
                                "title": { "type": "string", "description": "Issue title" },
                                "body": { "type": "string", "description": "Issue body" },
                                "labels": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Labels to add"
                                }
                            },
                            "required": ["owner", "repo", "title"]
                        }),
                        None,
                    ),
                ),
                (
                    "list_issues",
                    tool(
                        Some("List issues in a repository"),
                        json!({
                            "type": "object",
                            "properties": {
                                "owner": { "type": "string" },
                                "repo": { "type": "string" },
                                "state": { "type": "string", "enum": ["open", "closed", "all"] },
                                "per_page": { "type": "number" }
                            },
                            "required": ["owner", "repo"]
                        }),
                        None,
                    ),
                ),
            ]);

            assert_eq!(
                result,
                [
                    "type CreateIssueInput = {",
                    "    /** Repository owner */",
                    "    owner: string;",
                    "    /** Repository name */",
                    "    repo: string;",
                    "    /** Issue title */",
                    "    title: string;",
                    "    /** Issue body */",
                    "    body?: string;",
                    "    /** Labels to add */",
                    "    labels?: Array<string>;",
                    "}",
                    "type CreateIssueOutput = unknown",
                    "type ListIssuesInput = {",
                    "    owner: string;",
                    "    repo: string;",
                    "    state?: \"open\" | \"closed\" | \"all\";",
                    "    per_page?: number;",
                    "}",
                    "type ListIssuesOutput = unknown",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Create a GitHub issue",
                    "\t * @param input.owner - Repository owner",
                    "\t * @param input.repo - Repository name",
                    "\t * @param input.title - Issue title",
                    "\t * @param input.body - Issue body",
                    "\t * @param input.labels - Labels to add",
                    "\t */",
                    "\tcreate_issue: (input: CreateIssueInput) => Promise<CreateIssueOutput>;",
                    "",
                    "\t/**",
                    "\t * List issues in a repository",
                    "\t */",
                    "\tlist_issues: (input: ListIssuesInput) => Promise<ListIssuesOutput>;",
                    "}"
                ]
                .join("\n")
            );
        }
    }

    // The JSON Schema half of schema-conversion.test.ts. Its `testBoth` helper
    // runs each case once with a `jsonSchema()` wrapper and once with Zod; the
    // JSON Schema runs go through `generate_types_from_json_schema`.
    mod schema_conversion {
        use super::*;

        mod basic_types {
            use super::*;

            // Rust port: not ported: the "(Zod)" twins of these tests: Zod has no
            // Rust counterpart; the JSON Schema twins make the same assertions.
            // (5 twins.)

            #[test]
            fn simple_object_with_required_field_json_schema() {
                let result = generate(vec![(
                    "getUser",
                    tool(
                        Some("Get a user"),
                        json!({
                            "type": "object",
                            "properties": { "id": { "type": "string" } },
                            "required": ["id"]
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("type GetUserInput"));
                assert!(result.contains("id: string;"));
                assert!(result.contains("type GetUserOutput = unknown"));
            }

            #[test]
            fn nested_objects_json_schema() {
                let result = generate(vec![(
                    "createOrder",
                    tool(
                        Some("Create an order"),
                        json!({
                            "type": "object",
                            "properties": {
                                "user": {
                                    "type": "object",
                                    "properties": {
                                        "name": { "type": "string" },
                                        "email": { "type": "string" }
                                    }
                                }
                            }
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("user?:"));
                assert!(result.contains("name?: string;"));
                assert!(result.contains("email?: string;"));
            }

            #[test]
            fn arrays_json_schema() {
                let result = generate(vec![(
                    "search",
                    tool(
                        Some("Search"),
                        json!({
                            "type": "object",
                            "properties": {
                                "tags": { "type": "array", "items": { "type": "string" } }
                            }
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("tags?: Array<string>;"));
            }

            #[test]
            fn string_enums_json_schema() {
                let result = generate(vec![(
                    "sort",
                    tool(
                        Some("Sort items"),
                        json!({
                            "type": "object",
                            "properties": {
                                "order": { "type": "string", "enum": ["asc", "desc"] }
                            }
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("\"asc\" | \"desc\""));
            }

            #[test]
            fn required_vs_optional_fields_json_schema() {
                let result = generate(vec![(
                    "query",
                    tool(
                        Some("Query data"),
                        json!({
                            "type": "object",
                            "properties": {
                                "query": { "type": "string" },
                                "limit": { "type": "number" }
                            },
                            "required": ["query"]
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("query: string;"));
                assert!(result.contains("limit?: number;"));
            }
        }

        mod descriptions_and_js_doc {
            use super::*;

            // Rust port: not ported: the "(Zod)" twins of these tests: Zod has no
            // Rust counterpart; the JSON Schema twins make the same assertions.
            // (3 twins.)

            #[test]
            fn field_descriptions_in_js_doc_and_param_json_schema() {
                let result = generate(vec![(
                    "search",
                    tool(
                        Some("Search the web"),
                        json!({
                            "type": "object",
                            "properties": {
                                "query": { "type": "string", "description": "Search query" },
                                "limit": { "type": "number", "description": "Max results" }
                            }
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("/** Search query */"));
                assert!(result.contains("/** Max results */"));
                assert!(result.contains("@param input.query - Search query"));
                assert!(result.contains("@param input.limit - Max results"));
            }

            #[test]
            fn newline_normalization_in_tool_descriptions_json_schema() {
                let result = generate(vec![(
                    "test",
                    tool(
                        Some("Tool that does\nmultiple things\r\non multiple lines"),
                        json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
                        None,
                    ),
                )]);
                assert!(result.contains("Tool that does multiple things on multiple lines"));
            }

            #[test]
            fn newline_normalization_in_field_descriptions_json_schema() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "field": {
                                "type": "string",
                                "description": "Line one\nLine two\r\nLine three"
                            }
                        }
                    }),
                );
                assert!(result.contains("/** Line one Line two Line three */"));
                assert!(!result.contains("Line one\n"));
            }

            #[test]
            fn escapes_in_property_descriptions_json_only() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "field": {
                                "type": "string",
                                "description": "Value like */ can break comments"
                            }
                        }
                    }),
                );

                assert!(result.contains("*\\/"));
                assert!(!result.contains("/** Value like */ can"));
            }

            #[test]
            fn escapes_in_tool_descriptions_json_only() {
                let result = generate(vec![(
                    "test",
                    tool(
                        Some("A tool with */ in description"),
                        json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
                        None,
                    ),
                )]);

                assert!(result.contains("*\\/"));
                // `/\* A tool with \*\/ in/` has no match.
                assert!(!result.contains("* A tool with */ in"));
            }

            #[test]
            fn uses_multi_line_js_doc_when_both_description_and_format_are_present_json_only() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "email": {
                                "type": "string",
                                "description": "User email address",
                                "format": "email"
                            }
                        }
                    }),
                );

                assert!(result.contains("* User email address"));
                assert!(result.contains("* @format email"));
                assert!(!result.contains("/** User email address @format email */"));
            }

            #[test]
            fn uses_single_line_js_doc_when_only_format_is_present_json_only() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "id": { "type": "string", "format": "uuid" } }
                    }),
                );

                assert!(result.contains("/** @format uuid */"));
            }
        }

        mod unions_and_intersections {
            use super::*;

            // Rust port: not ported: the "(Zod)" twins of these tests: Zod has no
            // Rust counterpart; the JSON Schema twins make the same assertions.
            // (2 twins.)

            #[test]
            fn any_of_union_types_json_schema() {
                let result = generate(vec![(
                    "getValue",
                    tool(
                        Some("Get value"),
                        json!({
                            "type": "object",
                            "properties": {
                                "value": { "anyOf": [{ "type": "string" }, { "type": "number" }] }
                            }
                        }),
                        None,
                    ),
                )]);
                assert!(result.contains("string | number"));
            }

            #[test]
            fn nullable_field_via_any_of_with_null_json_schema() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "name": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
                        }
                    }),
                );
                assert!(result.contains("string | null"));
            }

            #[test]
            fn handles_all_of_intersection_types_json_only() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "val": {
                                "allOf": [
                                    { "type": "object", "properties": { "a": { "type": "string" } } },
                                    { "type": "object", "properties": { "b": { "type": "number" } } }
                                ]
                            }
                        }
                    }),
                );

                assert!(result.contains(" & "));
                assert!(result.contains("a?: string;"));
                assert!(result.contains("b?: number;"));
            }

            #[test]
            fn handles_one_of_union_types_with_3_members_json_only() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "val": {
                                "oneOf": [
                                    { "type": "string" },
                                    { "type": "number" },
                                    { "type": "boolean" }
                                ]
                            }
                        }
                    }),
                );

                assert!(result.contains("string | number | boolean"));
            }
        }

        mod output_schemas {
            use super::*;

            // Rust port: not ported: the "(Zod)" twins of these tests: Zod has no
            // Rust counterpart; the JSON Schema twins make the same assertions.
            // (2 twins.)

            #[test]
            fn typed_output_schema_json_schema() {
                let result = generate(vec![(
                    "getWeather",
                    tool(
                        Some("Get weather"),
                        json!({ "type": "object", "properties": { "city": { "type": "string" } } }),
                        Some(json!({
                            "type": "object",
                            "properties": {
                                "temperature": { "type": "number" },
                                "conditions": { "type": "string" }
                            }
                        })),
                    ),
                )]);
                assert!(result.contains("type GetWeatherOutput"));
                assert!(!result.contains("GetWeatherOutput = unknown"));
                assert!(result.contains("temperature?: number;"));
                assert!(result.contains("conditions?: string;"));
            }

            #[test]
            fn complex_input_output_schemas_json_schema() {
                let result = generate(vec![(
                    "getWeather",
                    tool(
                        Some("Get weather for a city"),
                        json!({
                            "type": "object",
                            "properties": {
                                "city": { "type": "string", "description": "City name" },
                                "units": { "type": "string", "enum": ["celsius", "fahrenheit"] }
                            },
                            "required": ["city"]
                        }),
                        Some(json!({
                            "type": "object",
                            "properties": {
                                "temperature": { "type": "number" },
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
                        })),
                    ),
                )]);

                // Input
                assert!(result.contains("type GetWeatherInput"));
                assert!(result.contains("city: string"));
                assert!(result.contains("units?:"));
                assert!(result.contains("\"celsius\""));
                assert!(result.contains("\"fahrenheit\""));

                // Output
                assert!(result.contains("type GetWeatherOutput"));
                assert!(!result.contains("GetWeatherOutput = unknown"));
                assert!(result.contains("temperature"));
                assert!(result.contains("conditions"));
                assert!(result.contains("forecast?:"));
                assert!(result.contains("day?: string"));
                assert!(result.contains("high?: number"));
                assert!(result.contains("low?: number"));

                // JSDoc
                assert!(result.contains("@param input.city - City name"));
            }
        }

        mod ref_resolution {
            use super::*;

            #[test]
            fn resolves_defs_refs() {
                let result = generate(vec![(
                    "create",
                    tool(
                        Some("Create"),
                        json!({
                            "type": "object",
                            "properties": { "address": { "$ref": "#/$defs/Address" } },
                            "$defs": {
                                "Address": {
                                    "type": "object",
                                    "properties": {
                                        "street": { "type": "string" },
                                        "city": { "type": "string" }
                                    }
                                }
                            }
                        }),
                        None,
                    ),
                )]);

                assert!(result.contains("street?: string;"));
                assert!(result.contains("city?: string;"));
            }

            #[test]
            fn resolves_definitions_refs() {
                let result = generate(vec![(
                    "create",
                    tool(
                        Some("Create"),
                        json!({
                            "type": "object",
                            "properties": { "item": { "$ref": "#/definitions/Item" } },
                            "definitions": {
                                "Item": {
                                    "type": "object",
                                    "properties": { "name": { "type": "string" } }
                                }
                            }
                        }),
                        None,
                    ),
                )]);

                assert!(result.contains("name?: string;"));
            }

            #[test]
            fn returns_unknown_for_unresolvable_ref() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "$ref": "#/definitions/DoesNotExist" } }
                    }),
                );

                assert!(result.contains("val?: unknown;"));
            }

            #[test]
            fn returns_unknown_for_external_url_ref() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "$ref": "https://example.com/schema.json" } }
                    }),
                );

                assert!(result.contains("val?: unknown;"));
            }

            #[test]
            fn resolves_nested_ref_chains() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "item": { "$ref": "#/$defs/Wrapper" } },
                        "$defs": {
                            "Wrapper": {
                                "type": "object",
                                "properties": { "inner": { "$ref": "#/$defs/Inner" } }
                            },
                            "Inner": {
                                "type": "object",
                                "properties": { "value": { "type": "number" } }
                            }
                        }
                    }),
                );

                assert!(result.contains("value?: number;"));
            }
        }

        mod circular_schemas {
            use super::*;

            #[test]
            fn handles_self_referencing_ref_without_stack_overflow() {
                // Should not throw
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "child": { "$ref": "#" } }
                    }),
                );

                assert!(result.contains("type TestInput"));
            }

            #[test]
            fn handles_deeply_nested_schemas_hitting_depth_limit() {
                // Build a schema 30 levels deep
                let mut schema = json!({ "type": "string" });
                for _ in 0..30 {
                    schema = json!({ "type": "object", "properties": { "nested": schema } });
                }

                let result = generate(vec![("deep", tool(Some("Deep"), schema, None))]);

                assert!(result.contains("type DeepInput"));
                // At some point it should hit the depth limit and emit `unknown`
                assert!(result.contains("unknown"));
            }
        }

        mod edge_cases {
            use super::*;

            #[test]
            fn maps_true_schema_to_unknown_and_false_schema_to_never() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "anything": true, "nothing": false }
                    }),
                );

                assert!(result.contains("anything?: unknown;"));
                assert!(result.contains("nothing?: never;"));
            }

            #[test]
            fn handles_type_array_like_string_null() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "type": ["string", "null"] } }
                    }),
                );

                assert!(result.contains("string | null"));
            }

            #[test]
            fn maps_integer_to_number() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "count": { "type": "integer" } }
                    }),
                );

                assert!(result.contains("count?: number;"));
            }

            #[test]
            fn handles_bare_array_type_without_items() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "list": { "type": "array" } }
                    }),
                );

                assert!(result.contains("list?: unknown[];"));
            }

            #[test]
            fn handles_empty_enum_as_never() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "enum": [] } }
                    }),
                );

                assert!(result.contains("val?: never;"));
            }

            #[test]
            fn applies_open_api_nullable_true_to_produce_union_with_null() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "name": { "type": "string", "nullable": true } }
                    }),
                );

                assert!(result.contains("string | null"));
            }
        }

        mod property_name_safety {
            use super::*;

            #[test]
            fn escapes_control_characters_in_property_names() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "has\nnewline": { "type": "string" },
                            "has\ttab": { "type": "string" }
                        }
                    }),
                );

                assert!(result.contains("\\n"));
                assert!(result.contains("\\t"));
                assert!(!result.contains("\n    has\n"));
            }

            #[test]
            fn escapes_quotes_in_property_names() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "has\"quote": { "type": "string" } }
                    }),
                );

                assert!(result.contains("\\\""));
            }

            #[test]
            fn handles_empty_string_property_name() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "": { "type": "string" } }
                    }),
                );

                assert!(result.contains("\"\""));
            }
        }

        mod enum_const_values {
            use super::*;

            #[test]
            fn escapes_special_chars_in_enum_strings() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "val": { "type": "string", "enum": ["say \"hello\"", "back\\slash"] }
                        }
                    }),
                );

                assert!(result.contains("say \\\"hello\\\""));
                assert!(result.contains("back\\\\slash"));
            }

            #[test]
            fn handles_null_in_enum() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "enum": ["a", null, "b"] } }
                    }),
                );

                assert!(result.contains("\"a\" | null | \"b\""));
            }

            #[test]
            fn escapes_special_chars_in_const() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "const": "line \"one\"" } }
                    }),
                );

                assert!(result.contains("line \\\"one\\\""));
            }

            #[test]
            fn serializes_object_enum_values_with_json_stringify() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "enum": [{ "key": "value" }, "plain"] } }
                    }),
                );

                assert!(result.contains("{\"key\":\"value\"}"));
                assert!(!result.contains("[object Object]"));
            }

            #[test]
            fn serializes_array_enum_values_with_json_stringify() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "enum": [[1, 2, 3], "plain"] } }
                    }),
                );

                assert!(result.contains("[1,2,3]"));
                assert!(!result.contains("[object Object]"));
            }

            #[test]
            fn serializes_object_const_values_with_json_stringify() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "val": { "const": { "nested": true } } }
                    }),
                );

                assert!(result.contains("{\"nested\":true}"));
            }
        }

        mod additional_properties {
            use super::*;

            #[test]
            fn emits_index_signature_for_additional_properties_true() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": { "name": { "type": "string" } },
                        "additionalProperties": true
                    }),
                );

                assert!(result.contains("name?: string;"));
                assert!(result.contains("[key: string]: unknown;"));
            }

            #[test]
            fn emits_typed_index_signature_for_typed_additional_properties() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "additionalProperties": { "type": "string" }
                    }),
                );

                assert!(result.contains("[key: string]: string;"));
            }

            #[test]
            fn returns_empty_object_type_when_no_properties_and_additional_properties_is_false() {
                let result = generate_one(
                    "test",
                    json!({ "type": "object", "additionalProperties": false }),
                );

                assert!(result.contains("type TestInput = {}"));
                assert!(!result.contains("Record<string, unknown>"));
            }

            #[test]
            fn returns_record_string_unknown_when_no_properties_and_no_additional_properties_constraint()
             {
                let result = generate_one("test", json!({ "type": "object" }));

                assert!(result.contains("Record<string, unknown>"));
            }
        }

        mod tuple_support {
            use super::*;

            #[test]
            fn handles_items_as_array_draft_07_tuples() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "pair": {
                                "type": "array",
                                "items": [{ "type": "string" }, { "type": "number" }]
                            }
                        }
                    }),
                );

                assert!(result.contains("[string, number]"));
            }

            #[test]
            fn handles_prefix_items_json_schema_2020_12() {
                let result = generate_one(
                    "test",
                    json!({
                        "type": "object",
                        "properties": {
                            "triple": {
                                "type": "array",
                                "prefixItems": [
                                    { "type": "string" },
                                    { "type": "number" },
                                    { "type": "boolean" }
                                ]
                            }
                        }
                    }),
                );

                assert!(result.contains("[string, number, boolean]"));
            }
        }

        mod codemode_declaration {
            use super::*;

            // Rust port: not ported: the "(Zod)" twins of these tests: Zod has no
            // Rust counterpart; the JSON Schema twins make the same assertions.
            // (2 twins: "generates proper codemode declaration (Zod)" and the
            // Zod run of "tool name sanitization with hyphens".)

            #[test]
            fn generates_proper_codemode_declaration_json_schema() {
                let result = generate(vec![
                    (
                        "tool1",
                        tool(
                            Some("First tool"),
                            json!({ "type": "object", "properties": { "a": { "type": "string" } } }),
                            None,
                        ),
                    ),
                    (
                        "tool2",
                        tool(
                            Some("Second tool"),
                            json!({ "type": "object", "properties": { "b": { "type": "number" } } }),
                            None,
                        ),
                    ),
                ]);

                assert!(result.contains("declare const codemode: {"));
                assert!(result.contains("tool1: (input: Tool1Input) => Promise<Tool1Output>;"));
                assert!(result.contains("tool2: (input: Tool2Input) => Promise<Tool2Output>;"));
            }

            #[test]
            fn tool_name_sanitization_with_hyphens_json_schema() {
                let result = generate(vec![(
                    "get-user",
                    tool(
                        Some("Get user"),
                        json!({ "type": "object", "properties": { "id": { "type": "string" } } }),
                        None,
                    ),
                )]);

                assert!(result.contains("get_user: (input: GetUserInput)"));
            }
        }
    }

    // Rust port: extra tests (not in json-schema-types.test.ts)

    mod extras {
        use super::*;

        #[test]
        fn a_schema_reached_twice_through_refs_is_not_a_cycle() {
            let schema = json!({
                "anyOf": [
                    { "$ref": "#/definitions/A" },
                    { "$ref": "#/definitions/A" }
                ],
                "definitions": { "A": { "type": "string" } }
            });
            assert_eq!(convert(schema, "T"), "type T = string | string");
            // A sibling reached through an array index, not an ancestor.
            let schema = json!({ "anyOf": [{ "type": "string" }, { "$ref": "#/anyOf/0" }] });
            assert_eq!(convert(schema, "T"), "type T = string | string");
        }

        #[test]
        fn a_ref_back_to_an_ancestor_is_a_cycle() {
            let schema = json!({
                "$ref": "#/definitions/Node",
                "definitions": {
                    "Node": {
                        "type": "object",
                        "properties": { "next": { "$ref": "#/definitions/Node" } }
                    }
                }
            });
            assert_eq!(convert(schema, "T"), "type T = {\n    next?: unknown;\n}");
            let schema = json!({ "type": "object", "properties": { "self": { "$ref": "#" } } });
            assert_eq!(convert(schema, "T"), "type T = {\n    self?: unknown;\n}");
        }

        #[test]
        fn the_depth_limit_gives_unknown() {
            let mut schema = json!({ "type": "string" });
            for _ in 0..25 {
                schema = json!({ "type": "array", "items": schema });
            }
            let result = convert(schema, "T");
            assert!(result.ends_with(&format!("unknown{}", ">".repeat(20))));
            assert_eq!(result.matches("Array<").count(), 20);
        }

        #[test]
        fn falsy_keywords_are_ignored() {
            assert_eq!(
                convert(json!({ "$ref": "", "type": "string" }), "T"),
                "type T = string"
            );
            assert_eq!(
                convert(json!({ "anyOf": 0, "enum": "", "type": "number" }), "T"),
                "type T = number"
            );
            assert_eq!(
                convert(
                    json!({ "type": "object", "properties": 0, "required": "", "items": 0 }),
                    "T"
                ),
                "type T = Record<string, unknown>"
            );
            assert_eq!(
                convert(
                    json!({
                        "type": "object",
                        "properties": { "a": { "type": "string", "description": "", "format": "uri" } }
                    }),
                    "T"
                ),
                "type T = {\n    /** @format uri */\n    a?: string;\n}"
            );
        }

        #[test]
        fn unresolvable_refs_give_unknown() {
            assert_eq!(
                convert(json!({ "$ref": "http://x/y" }), "T"),
                "type T = unknown"
            );
            assert_eq!(
                convert(json!({ "$ref": "#/nope" }), "T"),
                "type T = unknown"
            );
            // A boolean found by the walk is a boolean schema, but `false` is
            // falsy, so `!resolved` gives "unknown" and not "never".
            assert_eq!(
                convert(
                    json!({ "anyOf": [{ "$ref": "#/d/t" }, { "$ref": "#/d/f" }], "d": { "t": true, "f": false } }),
                    "T"
                ),
                "type T = unknown | unknown"
            );
            // "#/anyOf/00" is not a canonical array index.
            assert_eq!(
                convert(json!({ "anyOf": [{ "$ref": "#/anyOf/00" }] }), "T"),
                "type T = unknown"
            );
        }

        #[test]
        fn json_pointer_escapes_are_decoded() {
            let schema = json!({
                "anyOf": [
                    { "$ref": "#/definitions/a~1b" },
                    { "$ref": "#/definitions/c~0d" },
                    { "$ref": "#/definitions/~01" }
                ],
                "definitions": {
                    "a/b": { "type": "string" },
                    "c~d": { "type": "number" },
                    "~1": { "type": "boolean" }
                }
            });
            assert_eq!(convert(schema, "T"), "type T = string | number | boolean");
        }

        #[test]
        fn a_null_schema_is_an_error() {
            assert!(json_schema_to_type(&json!(null), "T").is_err());
            assert!(
                json_schema_to_type(
                    &json!({ "type": "object", "properties": { "a": null } }),
                    "T"
                )
                .is_err()
            );
            assert!(json_schema_to_type(&json!({ "anyOf": [null] }), "T").is_err());
        }

        #[test]
        fn wrong_keyword_types_are_errors() {
            for schema in [
                json!({ "anyOf": "x" }),
                json!({ "oneOf": {} }),
                json!({ "allOf": 5 }),
                json!({ "enum": "abc" }),
                json!({ "$ref": 5 }),
                json!({ "type": "object", "required": 5 }),
                json!({ "type": "object", "properties": { "a": { "description": 5 } } }),
                json!({ "type": "object", "properties": { "a": { "format": {} } } }),
            ] {
                assert!(json_schema_to_type(&schema, "T").is_err(), "{schema}");
            }
        }

        #[test]
        fn non_object_schemas_fall_through_to_unknown() {
            assert_eq!(convert(json!(true), "T"), "type T = unknown");
            assert_eq!(convert(json!(false), "T"), "type T = never");
            assert_eq!(convert(json!(5), "T"), "type T = unknown");
            assert_eq!(convert(json!("x"), "T"), "type T = unknown");
            assert_eq!(convert(json!([1]), "T"), "type T = unknown");
        }

        #[test]
        fn enum_and_const_values_print_like_javascript() {
            assert_eq!(
                convert(
                    json!({ "enum": [1.0, 1e21, 0.1, -0.0, 1.5e-7, true, false, null, "a\"b"] }),
                    "T"
                ),
                "type T = 1 | 1e+21 | 0.1 | 0 | 1.5e-7 | true | false | null | \"a\\\"b\""
            );
            assert_eq!(
                convert(json!({ "enum": [[1.0, "x"], { "a": 1e21 }] }), "T"),
                "type T = [1,\"x\"] | {\"a\":1e+21}"
            );
            assert_eq!(convert(json!({ "const": 1e21 }), "T"), "type T = 1e+21");
            assert_eq!(convert(json!({ "const": null }), "T"), "type T = null");
            assert_eq!(convert(json!({ "const": false }), "T"), "type T = false");
            assert_eq!(
                convert(json!({ "const": 5, "nullable": true }), "T"),
                "type T = 5 | null"
            );
        }

        #[test]
        fn descriptions_and_formats_become_doc_comments() {
            let result = convert(
                json!({
                    "type": "object",
                    "properties": {
                        "a": { "type": "string", "description": "one\r\ntwo\nthree\rfour */" },
                        "b": { "type": "string", "description": "d", "format": "date" },
                        "c": { "type": "string", "format": "uri" }
                    },
                    "required": "a"
                }),
                "T",
            );
            assert_eq!(
                result,
                [
                    "type T = {",
                    "    /** one two three\rfour *\\/ */",
                    "    a: string;",
                    "    /**",
                    "     * d",
                    "     * @format date",
                    "     */",
                    "    b?: string;",
                    "    /** @format uri */",
                    "    c?: string;",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        fn boolean_properties_and_additional_properties() {
            assert_eq!(
                convert(
                    json!({ "properties": { "a": true, "b-c": false }, "required": ["b-c"] }),
                    "T"
                ),
                "type T = {\n    a?: unknown;\n    \"b-c\": never;\n}"
            );
            assert_eq!(
                convert(
                    json!({ "type": "object", "additionalProperties": true }),
                    "T"
                ),
                "type T = {\n    [key: string]: unknown;\n}"
            );
            assert_eq!(
                convert(
                    json!({ "type": "object", "additionalProperties": { "type": "number" } }),
                    "T"
                ),
                "type T = {\n    [key: string]: number;\n}"
            );
            assert_eq!(
                convert(
                    json!({ "type": "object", "additionalProperties": false }),
                    "T"
                ),
                "type T = {}"
            );
        }

        #[test]
        fn tuples() {
            assert_eq!(
                convert(
                    json!({ "type": "array", "prefixItems": [{ "type": "string" }, { "type": "number" }] }),
                    "T"
                ),
                "type T = [string, number]"
            );
            assert_eq!(
                convert(
                    json!({ "type": "array", "items": [{ "type": "string" }] }),
                    "T"
                ),
                "type T = [string]"
            );
            assert_eq!(
                convert(json!({ "type": "array" }), "T"),
                "type T = unknown[]"
            );
        }

        #[test]
        fn a_string_properties_value_has_one_entry_per_utf16_unit() {
            assert_eq!(
                convert(json!({ "properties": "ab", "required": "1" }), "T"),
                "type T = {\n    \"0\"?: unknown;\n    \"1\": unknown;\n}"
            );
        }

        #[test]
        fn has_top_level_union_scans_like_the_typescript() {
            assert!(has_top_level_union("a | b"));
            assert!(!has_top_level_union("{ a: b | c }"));
            assert!(!has_top_level_union("\"a|b\""));
            assert!(!has_top_level_union("\"a\\\"|b\""));
            assert!(!has_top_level_union("/* a | b */ c"));
            assert!(has_top_level_union("/* a */ b | c"));
            // An unterminated comment ends the scan.
            assert!(!has_top_level_union("/* a | b"));
            assert!(has_top_level_union("é | b"));
            assert!(!has_top_level_union("Array<a | b>"));
        }
    }
    mod generate_extras {
        use super::*;

        #[test]
        fn a_tool_whose_schema_fails_gets_unknown_types_and_neighbours_are_unaffected() {
            let result = generate(vec![
                (
                    "good",
                    tool(Some("Fine"), json!({ "type": "string" }), None),
                ),
                (
                    "bad-tool",
                    tool(
                        Some("Ignored */ description"),
                        json!({ "anyOf": "x", "properties": { "a": { "description": "kept?" } } }),
                        Some(json!({ "type": "number" })),
                    ),
                ),
                ("last", tool(None, json!({ "type": "number" }), None)),
            ]);

            assert_eq!(
                result,
                [
                    "type GoodInput = string",
                    "type GoodOutput = unknown",
                    "type BadToolInput = unknown",
                    "type BadToolOutput = unknown",
                    "type LastInput = number",
                    "type LastOutput = unknown",
                    "",
                    "declare const codemode: {",
                    "\t/**",
                    "\t * Fine",
                    "\t */",
                    "\tgood: (input: GoodInput) => Promise<GoodOutput>;",
                    "",
                    "\t/**",
                    "\t * bad-tool",
                    "\t */",
                    "\tbad_tool: (input: BadToolInput) => Promise<BadToolOutput>;",
                    "",
                    "\t/**",
                    "\t * last",
                    "\t */",
                    "\tlast: (input: LastInput) => Promise<LastOutput>;",
                    "}"
                ]
                .join("\n")
            );
        }

        #[test]
        fn a_failing_output_schema_takes_the_catch_branch_for_the_whole_tool() {
            let result = generate(vec![(
                "t",
                tool(
                    Some("D"),
                    json!({ "type": "string" }),
                    Some(json!({ "enum": 5 })),
                ),
            )]);
            assert!(result.contains("type TInput = unknown\ntype TOutput = unknown"));
            assert!(result.contains("\t * t\n"));
        }

        #[test]
        fn descriptions_with_comment_terminators_and_newlines() {
            let result = generate(vec![(
                "t",
                tool(
                    Some("  A */ b\r\nc\nd\re  "),
                    json!({
                        "type": "object",
                        "properties": {
                            "p": { "type": "string", "description": "x */\ny\r\nz" }
                        }
                    }),
                    None,
                ),
            )]);
            assert!(result.contains("\t * A *\\/ b c d\re\n"));
            assert!(result.contains("\t * @param input.p - x *\\/ y z\n"));
            assert!(result.contains("    /** x *\\/ y z */\n"));
        }

        #[test]
        fn a_blank_description_falls_back_to_the_tool_name() {
            let result = generate(vec![(
                "my*/tool",
                tool(Some(" \u{feff}\n "), json!({ "type": "string" }), None),
            )]);
            assert!(result.contains("\t * my*\\/tool\n"));
            assert!(result.contains("\tmytool: (input: MytoolInput)"));
        }

        #[test]
        fn tool_names_are_sanitised_and_pascal_cased() {
            let result = generate(vec![
                (
                    "get_user-info.v2",
                    tool(None, json!({ "type": "string" }), None),
                ),
                ("class", tool(None, json!({ "type": "string" }), None)),
                ("3d", tool(None, json!({ "type": "string" }), None)),
            ]);
            assert!(result.contains("type GetUserInfoV2Input = string"));
            assert!(result.contains(
                "\tget_user_info_v2: (input: GetUserInfoV2Input) => Promise<GetUserInfoV2Output>;"
            ));
            assert!(result.contains("type Class_Input = string"));
            assert!(result.contains("\tclass_: (input: Class_Input)"));
            assert!(result.contains("type _3dInput = string"));
        }

        #[test]
        fn falsy_output_schemas_count_as_absent() {
            for output in [json!(false), json!(null), json!(0), json!("")] {
                let result = generate(vec![(
                    "t",
                    tool(None, json!({ "type": "string" }), Some(output)),
                )]);
                assert!(result.contains("type TOutput = unknown"), "{result}");
            }
            // `true` is truthy and converts to `unknown`; an empty object too.
            let result = generate(vec![(
                "t",
                tool(
                    None,
                    json!({ "type": "string" }),
                    Some(json!({ "type": "number" })),
                ),
            )]);
            assert!(result.contains("type TOutput = number"));
        }

        #[test]
        fn non_string_descriptions_are_formatted_like_a_template_literal() {
            let result = generate(vec![(
                "t",
                tool(
                    None,
                    json!({
                        "type": "object",
                        "properties": {
                            "a": { "description": 1.5 },
                            "b": { "description": { "x": 1 } },
                            "c": { "description": [1, null, ["x", true]] },
                            "d": { "description": true },
                            "e": { "description": 0 },
                            "f": { "description": "" },
                            "g": "plain",
                            "h": null
                        }
                    }),
                    None,
                ),
            )]);
            // The converter itself fails on the numeric `description` of `a`
            // (`desc.replace`), so the tool takes the catch branch.
            assert!(result.contains("type TInput = unknown"));

            // The extraction on its own never fails.
            let schema = json!({
                "properties": {
                    "a": { "description": 1.5 },
                    "b": { "description": { "x": 1 } },
                    "c": { "description": [1, null, ["x", true]] },
                    "d": { "description": true },
                    "e": { "description": 0 },
                    "f": { "description": "" },
                    "g": "plain",
                    "h": null,
                    "__proto__": { "description": "skipped" }
                }
            });
            assert_eq!(
                extract_json_schema_descriptions(&schema),
                vec![
                    ("a".to_string(), "1.5".to_string()),
                    ("b".to_string(), "[object Object]".to_string()),
                    ("c".to_string(), "1,,x,true".to_string()),
                    ("d".to_string(), "true".to_string()),
                ]
            );
            assert!(extract_json_schema_descriptions(&json!(null)).is_empty());
            assert!(extract_json_schema_descriptions(&json!({ "properties": "ab" })).is_empty());
            assert!(extract_json_schema_descriptions(&json!({ "properties": 5 })).is_empty());
        }
    }
}
