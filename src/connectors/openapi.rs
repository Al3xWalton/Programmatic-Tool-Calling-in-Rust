//! Port of packages/codemode/src/connectors/openapi.ts (codemode 0.5.9, 4d40001).
//!
//! Connector backed by an OpenAPI spec: one typed tool per operation, plus a
//! `request` escape hatch.

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use super::base::{
    CodemodeConnector, ConnectorState, ConnectorTool, ConnectorTools, connector_execute,
};
use crate::executor_types::BoxFuture;
use crate::js::{encode_uri_component, replace_first};
use crate::json_schema_types::{js_to_string, truthy};
use crate::utils::sanitize_tool_name;

// Rust port: `body` is `unknown`, where `undefined` (absent) differs from
// `null`. `Option<Value>` with this deserializer keeps that: absent is `None`,
// and `null` is `Some(Value::Null)`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

// Rust port: `indexmap` is built here without serde, so `headers`
// (`Record<string, string>`) is a `serde_json::Map`, which keeps order; its
// values are always strings when this crate builds them. `params` is a
// `Map<String, Value>` for the same reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenApiRequestOptions {
    /// Path or URL to call, with path params already substituted.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Query parameters to append to the URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Map<String, Value>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<Map<String, Value>>,
}

const HTTP_METHODS: [&str; 7] = ["get", "put", "post", "delete", "patch", "options", "head"];

// Rust port: `OpenApiParameter` and `OpenApiOperation` are not declared: the
// spec is untyped JSON, and TypeScript's casts over it are unchecked, so the
// fields are read straight from the `Value`.

/// Connector backed by an OpenAPI spec.
///
/// The base reads the spec **once, host-side** and derives one typed tool per
/// operation — so the model calls `api.get_repository({ owner, repo })` directly
/// (discoverable via `codemode.search` / `codemode.describe`, with input types)
/// instead of fetching the raw spec and hand-writing operation lookups on every
/// run. Deriving on the host costs zero prompt tokens.
///
/// Override two methods:
///
///   - `spec()`    returns the OpenAPI document (used to derive operations)
///   - `request()` performs the authenticated HTTP call
///
/// A low-level `request` tool is also exposed as an escape hatch for operations
/// the model can't reach through a derived tool.
///
/// The per-operation tool's input is a single object: top-level keys are the
/// operation's path/query/header parameters, plus a `body` key when the
/// operation has a JSON request body. The derived tool substitutes path params,
/// then hands `request()` a clean `{ path, method, params, body, headers }`.
///
/// (The sandbox-facing escape hatch is `request`, not `fetch`, because `fetch`
/// is reserved by `WorkerEntrypoint`.)
// Rust port: the abstract class is a trait, wrapped in an
// `OpenApiConnectorHost` that implements `CodemodeConnector` for it (two
// blanket impls of `CodemodeConnector`, this and `McpConnector`'s, would
// overlap). `spec()` may return a value or a promise in TypeScript; here it is
// always a future. The `protected` methods are all public. `Err(String)` is a
// thrown `Error`'s message.
// Rust port: not ported: the `Env` and `Props` generics and the constructor,
// which are Workers-only.
pub trait OpenApiConnector: Send + Sync + 'static {
    fn name(&self) -> String;

    fn instructions(&self) -> Option<String> {
        None
    }

    /// Decoration hook; see `CodemodeConnector::tool`.
    fn tool(&self, _name: &str, t: ConnectorTool) -> ConnectorTool {
        t
    }

    fn spec(&self) -> BoxFuture<'_, Result<Map<String, Value>, String>>;

    fn request(&self, options: OpenApiRequestOptions) -> BoxFuture<'_, Result<Value, String>>;

    /// Whether to also expose the raw `spec` document as a tool. Off by default.
    fn expose_spec(&self) -> bool {
        false
    }
}

/// An `OpenApiConnector` made into a `CodemodeConnector`.
// Rust port: `inner` is an `Arc` because each tool's `execute` outlives the
// `tools()` call and calls `inner.request(..)` or `inner.spec()`, as the
// TypeScript closures over `this` do.
pub struct OpenApiConnectorHost<T: OpenApiConnector> {
    inner: Arc<T>,
    state: ConnectorState,
}

impl<T: OpenApiConnector> OpenApiConnectorHost<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner: Arc::new(inner),
            state: ConnectorState::default(),
        }
    }
}

impl<T: OpenApiConnector> CodemodeConnector for OpenApiConnectorHost<T> {
    fn name(&self) -> String {
        self.inner.name()
    }

    fn instructions(&self) -> Option<String> {
        self.inner.instructions()
    }

    fn tool(&self, name: &str, t: ConnectorTool) -> ConnectorTool {
        self.inner.tool(name, t)
    }

    fn state(&self) -> &ConnectorState {
        &self.state
    }

    fn tools(&self) -> BoxFuture<'_, Result<ConnectorTools, String>> {
        Box::pin(async move {
            let doc = self.inner.spec().await?;
            let operations = derive_operations(&doc)?;

            let mut tools = ConnectorTools::new();

            if self.inner.expose_spec() {
                let inner = self.inner.clone();
                tools.insert(
                    "spec".to_string(),
                    ConnectorTool {
                        description: Some("Return the raw OpenAPI document.".to_string()),
                        input_schema: Some(json!({"type": "object", "properties": {}})),
                        output_schema: None,
                        requires_approval: false,
                        replay: None,
                        execute: connector_execute(move |_args, _ctx| {
                            let inner = inner.clone();
                            async move { inner.spec().await.map(Value::Object) }
                        }),
                        revert: None,
                    },
                );
            }

            let inner = self.inner.clone();
            tools.insert(
                "request".to_string(),
                ConnectorTool {
                    description: Some(
                        "Escape hatch: perform an authenticated request to a path (and optional method, params, body, headers). Prefer the per-operation tools.".to_string(),
                    ),
                    input_schema: Some(json!({
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "method": {"type": "string"},
                            "params": {"type": "object", "additionalProperties": true},
                            "body": {},
                            "headers": {"type": "object", "additionalProperties": {"type": "string"}}
                        },
                        "required": ["path"]
                    })),
                    output_schema: None,
                    requires_approval: false,
                    replay: None,
                    // Rust port: TypeScript's `args as OpenApiRequestOptions` is
                    // unchecked; here a malformed value, or `undefined`, is an
                    // `Err`.
                    execute: connector_execute(move |args, _ctx| {
                        let inner = inner.clone();
                        async move {
                            let options: OpenApiRequestOptions =
                                serde_json::from_value(args.unwrap_or(Value::Null))
                                    .map_err(|e| format!("Invalid arguments for request: {e}"))?;
                            inner.request(options).await
                        }
                    }),
                    revert: None,
                },
            );

            // Rust port: the derived operations are not cached by spec identity
            // (TypeScript's `operationCache`, a `WeakMap`): `resolved_tools`
            // already caches `tools()` once per connector, so the only
            // observable difference is how often a warning prints.
            for op in operations {
                let inner = self.inner.clone();
                let description = op.description.clone();
                let input_schema = op.input_schema.clone();
                let name = op.name.clone();
                let op = Arc::new(op);
                tools.insert(
                    name,
                    ConnectorTool {
                        description: Some(description),
                        input_schema: Some(input_schema),
                        output_schema: None,
                        requires_approval: false,
                        replay: None,
                        execute: connector_execute(move |args, _ctx| {
                            let inner = inner.clone();
                            let op = op.clone();
                            async move { inner.request(to_request(&op, args)).await }
                        }),
                        revert: None,
                    },
                );
            }

            Ok(tools)
        })
    }
}

// ---------------------------------------------------------------------------
// Operation derivation — pure.
// ---------------------------------------------------------------------------

// A parameter, as far as `toRequest` reads it.
// Rust port: `in` is kept as a string when it is one; `param.in === "path"`
// is a strict comparison, so any other value matches nothing.
struct Parameter {
    name: String,
    location: Option<String>,
}

struct DerivedOperation {
    name: String,
    description: String,
    input_schema: Value,
    path: String,
    method: &'static str,
    parameters: Vec<Parameter>,
}

const RESERVED_TOOL_NAMES: [&str; 2] = ["request", "spec"];

// Rust port: `field(v, key)` is `v?.[key]`: a missing key, a `null`, or a
// value that is not an object all give `None` (`undefined`).
fn field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value?.as_object()?.get(key)
}

// Rust port: a `paths` that is not an object counts as empty (TypeScript would
// throw a TypeError on `Object.entries` of some of them, or iterate characters
// of a string).
// Rust port: an operation or path item must be a JSON object; TypeScript also
// lets an array through (`typeof [] === "object"`), which this does not.
fn derive_operations(doc: &Map<String, Value>) -> Result<Vec<DerivedOperation>, String> {
    let root = Value::Object(doc.clone());
    let mut operations = Vec::new();
    let mut used: Vec<String> = Vec::new();

    let Some(Value::Object(paths)) = doc.get("paths") else {
        return Ok(operations);
    };
    for (path, item) in paths {
        let Value::Object(item) = item else {
            continue;
        };
        for method in HTTP_METHODS {
            let Some(Value::Object(operation)) = item.get(method) else {
                continue;
            };
            let name = operation_name(method, path, operation);
            if name.is_empty() {
                continue;
            }
            let reserved = RESERVED_TOOL_NAMES.contains(&name.as_str());
            if reserved || used.contains(&name) {
                eprintln!(
                    "[OpenApiConnector] operation {} {path} maps to tool name \"{name}\", which is {} — skipping. Set a unique operationId to expose it.",
                    method.to_uppercase(),
                    if reserved { "reserved" } else { "already used" }
                );
                continue;
            }
            used.push(name.clone());
            operations.push(build_operation(&root, path, method, operation, name)?);
        }
    }

    Ok(operations)
}

// Rust port: a truthy `operationId` that is not a string goes through
// `String(x)`, as `sanitizeToolName` would coerce it.
fn operation_name(method: &str, path: &str, operation: &Map<String, Value>) -> String {
    if let Some(id) = operation.get("operationId")
        && truthy(id)
    {
        return sanitize_tool_name(&js_to_string(id));
    }
    sanitize_tool_name(&format!("{method}_{path}"))
}

// Rust port: a `parameters` that is not an array counts as empty (TypeScript
// throws a TypeError on `.filter` of an object or a string). A parameter's
// truthy `name` that is not a string is used as `String(name)`, the property
// key it would become. A truthy `summary` or `description` that is not a
// string goes through `js_to_string`.
fn build_operation(
    doc: &Value,
    path: &str,
    method: &'static str,
    operation: &Map<String, Value>,
    name: String,
) -> Result<DerivedOperation, String> {
    let raw_parameters: &[Value] = match operation.get("parameters") {
        Some(Value::Array(items)) => items,
        _ => &[],
    };
    let parameters: Vec<&Map<String, Value>> = raw_parameters
        .iter()
        .filter_map(Value::as_object)
        .filter(|p| p.get("name").is_some_and(truthy))
        .collect();

    let request_body = operation.get("requestBody");
    let body_schema = resolve_ref(
        field(
            field(field(request_body, "content"), "application/json"),
            "schema",
        ),
        doc,
        &[],
    )?;
    let body_required = field(request_body, "required") == Some(&Value::Bool(true));

    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    for param in &parameters {
        let param_name = param.get("name").map(js_to_string).unwrap_or_default();
        let schema = resolve_ref(param.get("schema"), doc, &[])?
            .unwrap_or_else(|| Value::Object(Map::new()));
        properties.insert(
            param_name.clone(),
            with_description(schema, param.get("description")),
        );
        if param.get("required").is_some_and(truthy) {
            required.push(Value::String(param_name));
        }
    }
    if let Some(body_schema) = body_schema {
        properties.insert("body".to_string(), body_schema);
        if body_required {
            required.push(Value::String("body".to_string()));
        }
    }

    let mut input_schema = Map::new();
    input_schema.insert("type".to_string(), json!("object"));
    input_schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        input_schema.insert("required".to_string(), Value::Array(required));
    }

    let description = ["summary", "description"]
        .iter()
        .filter_map(|key| operation.get(*key))
        .find(|v| truthy(v))
        .map(js_to_string)
        .unwrap_or_else(|| format!("{} {path}", method.to_uppercase()));

    Ok(DerivedOperation {
        name,
        description,
        input_schema: Value::Object(input_schema),
        path: path.to_string(),
        method,
        parameters: parameters
            .iter()
            .map(|p| Parameter {
                name: p.get("name").map(js_to_string).unwrap_or_default(),
                location: p.get("in").and_then(Value::as_str).map(str::to_string),
            })
            .collect(),
    })
}

// Rust port: `args` that is not an object counts as `{}`. A `null` argument is
// present: it is `String(null)` in a path or header and `null` in the query,
// since only `undefined` (an absent key) is skipped. A parameter whose
// location is `cookie` (or anything else) is ignored.
fn to_request(op: &DerivedOperation, args: Option<Value>) -> OpenApiRequestOptions {
    let empty = Map::new();
    let input = match &args {
        Some(Value::Object(map)) => map,
        _ => &empty,
    };
    let mut resolved_path = op.path.clone();
    let mut query = Map::new();
    let mut headers = Map::new();

    for param in &op.parameters {
        let Some(value) = input.get(&param.name) else {
            continue;
        };
        match param.location.as_deref() {
            Some("path") => {
                resolved_path = replace_first(
                    &resolved_path,
                    &format!("{{{}}}", param.name),
                    &encode_uri_component(&js_to_string(value)),
                );
            }
            Some("query") => {
                query.insert(param.name.clone(), value.clone());
            }
            Some("header") => {
                headers.insert(param.name.clone(), Value::String(js_to_string(value)));
            }
            _ => {}
        }
    }

    OpenApiRequestOptions {
        path: resolved_path,
        method: Some(op.method.to_uppercase()),
        params: (!query.is_empty()).then_some(query),
        body: input.get("body").cloned(),
        headers: (!headers.is_empty()).then_some(headers),
    }
}

// ---------------------------------------------------------------------------
// Minimal local $ref inlining for input schemas.
// ---------------------------------------------------------------------------

// Rust port: `description` is the raw value: TypeScript only tests its
// truthiness. A schema that is `true` or `false` is returned as it is. Setting
// `description` on an existing key keeps its position, as in a JavaScript
// object spread.
fn with_description(schema: Value, description: Option<&Value>) -> Value {
    let Some(description) = description.filter(|d| truthy(d)) else {
        return schema;
    };
    let Value::Object(mut map) = schema else {
        return schema;
    };
    if map.get("description").is_none_or(Value::is_null) {
        map.insert("description".to_string(), description.clone());
    }
    Value::Object(map)
}

/// Inline local `#/...` `$ref`s so the generated input types are usable,
/// recursing through `properties`, `items`, `additionalProperties`, and the
/// `allOf`/`oneOf`/`anyOf` combinators. External refs and cycles degrade to an
/// open object rather than throwing.
// Rust port: `undefined` is `None`. A `null` schema is `Err` with V8's
// TypeError message, since `schema.$ref` throws on it; that propagates out of
// `tools()` as the throw does. A schema that is neither an object nor a
// boolean (a string, a number, an array) counts as `{}`: TypeScript would
// spread it into indexed characters, which is not ported. A `properties`
// that is truthy but not an object is left as it is. `seen` is per path: it is
// copied for each `$ref` hop, so the same ref in two sibling branches is
// resolved twice, and only a real cycle degrades. Sibling keys next to a
// `$ref` are dropped, tuple `items` and boolean `additionalProperties` are
// left as they are, and only `allOf`, `oneOf` and `anyOf` are walked.
fn resolve_ref(
    schema: Option<&Value>,
    root: &Value,
    seen: &[String],
) -> Result<Option<Value>, String> {
    let schema = match schema {
        None => return Ok(None),
        Some(Value::Bool(b)) => return Ok(Some(Value::Bool(*b))),
        Some(Value::Null) => {
            return Err("Cannot read properties of null (reading '$ref')".to_string());
        }
        Some(Value::Object(map)) => map,
        Some(_) => return Ok(Some(Value::Object(Map::new()))),
    };

    if let Some(Value::String(reference)) = schema.get("$ref") {
        if !reference.starts_with("#/") || seen.iter().any(|s| s == reference) {
            return Ok(Some(json!({"type": "object"})));
        }
        let segments: Vec<&str> = reference[2..].split('/').collect();
        let Some(target) = pointer(root, &segments) else {
            return Ok(Some(json!({"type": "object"})));
        };
        let mut seen_next = seen.to_vec();
        seen_next.push(reference.clone());
        return resolve_ref(Some(target), root, &seen_next);
    }

    let mut out = schema.clone();
    if let Some(Value::Object(props)) = schema.get("properties") {
        let mut resolved = Map::new();
        for (key, value) in props {
            let r = resolve_ref(Some(value), root, seen)?;
            resolved.insert(key.clone(), r.unwrap_or_else(|| json!({})));
        }
        out.insert("properties".to_string(), Value::Object(resolved));
    }
    if let Some(items) = schema.get("items")
        && truthy(items)
        && !items.is_array()
        && let Some(r) = resolve_ref(Some(items), root, seen)?
    {
        out.insert("items".to_string(), r);
    }
    if let Some(additional) = schema.get("additionalProperties")
        && matches!(additional, Value::Object(_) | Value::Array(_))
        && let Some(r) = resolve_ref(Some(additional), root, seen)?
    {
        out.insert("additionalProperties".to_string(), r);
    }
    for key in ["allOf", "oneOf", "anyOf"] {
        if let Some(Value::Array(branch)) = schema.get(key) {
            let mut resolved = Vec::new();
            for s in branch {
                let r = resolve_ref(Some(s), root, seen)?;
                resolved.push(r.unwrap_or_else(|| json!({})));
            }
            out.insert(key.to_string(), Value::Array(resolved));
        }
    }
    Ok(Some(Value::Object(out)))
}

// Rust port: `None` is `undefined`. A `0`, `""`, `false` or `null` met along
// the way gives `None`, as `!current` does. Arrays are indexed by canonical
// decimal keys only (not `length` or prototype members).
fn pointer<'a>(root: &'a Value, segments: &[&str]) -> Option<&'a Value> {
    let mut current = root;
    for segment in segments {
        let key = segment.replace("~1", "/").replace("~0", "~");
        if !truthy(current) {
            return None;
        }
        current = match current {
            Value::Object(map) => map.get(&key)?,
            Value::Array(items) => {
                let index: usize = key.parse().ok().filter(|i: &usize| i.to_string() == key)?;
                items.get(index)?
            }
            _ => return None,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    type Calls = Arc<Mutex<Vec<OpenApiRequestOptions>>>;

    struct Api {
        spec: Value,
        calls: Calls,
        expose: bool,
        spec_calls: Arc<Mutex<usize>>,
    }

    impl Api {
        fn new(spec: Value) -> Self {
            Api {
                spec,
                calls: Calls::default(),
                expose: false,
                spec_calls: Arc::default(),
            }
        }
    }

    impl OpenApiConnector for Api {
        fn name(&self) -> String {
            "repoApi".into()
        }
        fn spec(&self) -> BoxFuture<'_, Result<Map<String, Value>, String>> {
            if let Ok(mut n) = self.spec_calls.lock() {
                *n += 1;
            }
            Box::pin(async move { Ok(self.spec.as_object().cloned().unwrap_or_default()) })
        }
        fn request(&self, options: OpenApiRequestOptions) -> BoxFuture<'_, Result<Value, String>> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(options);
            }
            Box::pin(async { Ok(json!({"ok": true})) })
        }
        fn expose_spec(&self) -> bool {
            self.expose
        }
    }

    fn calls(calls: &Calls) -> Vec<OpenApiRequestOptions> {
        calls.lock().map(|c| c.clone()).unwrap_or_default()
    }

    fn repo_spec() -> Value {
        json!({
            "paths": {
                "/repos/{owner}/{repo}": {
                    "get": {
                        "operationId": "getRepo",
                        "summary": "Get a repository",
                        "parameters": [
                            {"name": "owner", "in": "path", "required": true, "schema": {"type": "string"}},
                            {"name": "repo", "in": "path", "required": true, "schema": {"type": "string"}},
                            {"name": "page", "in": "query", "schema": {"type": "integer"}}
                        ]
                    }
                },
                "/repos/{owner}/{repo}/issues": {
                    "post": {
                        "operationId": "createIssue",
                        "summary": "Create an issue",
                        "parameters": [
                            {"name": "owner", "in": "path", "required": true, "schema": {"type": "string"}},
                            {"name": "repo", "in": "path", "required": true, "schema": {"type": "string"}}
                        ],
                        "requestBody": {
                            "required": true,
                            "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Issue"}}}
                        }
                    }
                }
            },
            "components": {"schemas": {"Issue": {
                "type": "object",
                "properties": {"title": {"type": "string"}, "body": {"type": "string"}},
                "required": ["title"]
            }}}
        })
    }

    async fn tools_of(spec: Value) -> ConnectorTools {
        let host = OpenApiConnectorHost::new(Api::new(spec));
        host.tools().await.expect("tools")
    }

    fn schema_of(tools: &ConnectorTools, name: &str) -> Value {
        tools[name].input_schema.clone().expect("schema")
    }

    // A one-operation spec with a body schema, for the `$ref` tests.
    fn body_spec(schema: Value, components: Value) -> Value {
        json!({
            "paths": {"/x": {"post": {
                "operationId": "op",
                "requestBody": {"content": {"application/json": {"schema": schema}}}
            }}},
            "components": components
        })
    }

    async fn body_of(schema: Value, components: Value) -> Value {
        let tools = tools_of(body_spec(schema, components)).await;
        schema_of(&tools, "op")["properties"]["body"].clone()
    }

    mod open_api_connector {
        use super::*;

        #[tokio::test]
        async fn derives_one_tool_per_operation_plus_a_request_escape_hatch() {
            let host = OpenApiConnectorHost::new(Api::new(repo_spec()));
            let desc = host.describe().await.expect("describe");
            let mut keys: Vec<&String> = desc.descriptors.keys().collect();
            keys.sort();
            assert_eq!(keys, ["createIssue", "getRepo", "request"]);
            assert_eq!(
                desc.descriptors["getRepo"].description.as_deref(),
                Some("Get a repository")
            );
        }

        #[tokio::test]
        async fn builds_a_combined_input_schema_with_params_and_a_resolved_body() {
            let host = OpenApiConnectorHost::new(Api::new(repo_spec()));
            let desc = host.describe().await.expect("describe");
            let create = &desc.descriptors["createIssue"].input_schema;
            let properties = create["properties"].as_object().expect("properties");
            let mut keys: Vec<&String> = properties.keys().collect();
            keys.sort();
            assert_eq!(keys, ["body", "owner", "repo"]);
            // $ref into components resolved inline.
            assert_eq!(create["properties"]["body"]["type"], "object");
            assert_eq!(
                create["properties"]["body"]["properties"]["title"]["type"],
                "string"
            );
            assert_eq!(create["required"], json!(["owner", "repo", "body"]));
        }

        #[tokio::test]
        async fn substitutes_path_params_and_routes_query_body_to_request() {
            let api = Api::new(repo_spec());
            let recorded = api.calls.clone();
            let host = OpenApiConnectorHost::new(api);
            host.execute_tool(
                "getRepo",
                Some(json!({"owner": "cloudflare", "repo": "agents", "page": 2})),
                None,
            )
            .await
            .expect("getRepo");
            assert_eq!(
                calls(&recorded)[0],
                OpenApiRequestOptions {
                    path: "/repos/cloudflare/agents".into(),
                    method: Some("GET".into()),
                    params: json!({"page": 2}).as_object().cloned(),
                    body: None,
                    headers: None,
                }
            );

            host.execute_tool(
                "createIssue",
                Some(json!({"owner": "cloudflare", "repo": "agents", "body": {"title": "bug"}})),
                None,
            )
            .await
            .expect("createIssue");
            assert_eq!(
                calls(&recorded)[1],
                OpenApiRequestOptions {
                    path: "/repos/cloudflare/agents/issues".into(),
                    method: Some("POST".into()),
                    params: None,
                    body: Some(json!({"title": "bug"})),
                    headers: None,
                }
            );
        }
    }

    // Rust port: extra tests (not in connectors.test.ts)

    #[tokio::test]
    async fn expose_spec_adds_a_spec_tool_first_that_reads_the_spec_afresh() {
        let mut api = Api::new(repo_spec());
        api.expose = true;
        let count = api.spec_calls.clone();
        let host = OpenApiConnectorHost::new(api);
        let tools = host.resolved_tools().await.expect("tools");
        let names: Vec<&String> = tools.keys().collect();
        assert_eq!(names, ["spec", "request", "getRepo", "createIssue"]);
        let before = *count.lock().expect("lock");
        let out = host.execute_tool("spec", None, None).await.expect("spec");
        assert_eq!(out, repo_spec());
        assert_eq!(*count.lock().expect("lock"), before + 1);
        // Off by default.
        let tools = tools_of(repo_spec()).await;
        assert!(!tools.contains_key("spec"));
    }

    #[tokio::test]
    async fn reserved_and_duplicate_names_are_skipped() {
        let spec = json!({"paths": {
            "/a": {"get": {"operationId": "request"}, "put": {"operationId": "spec"},
                   "post": {"operationId": "dup"}},
            "/b": {"get": {"operationId": "dup"}, "post": {"operationId": "ok"}}
        }});
        let tools = tools_of(spec).await;
        let names: Vec<&String> = tools.keys().collect();
        assert_eq!(names, ["request", "dup", "ok"]);
        // `request` is the escape hatch, not the skipped operation.
        assert!(
            tools["request"]
                .description
                .as_deref()
                .is_some_and(|d| d.starts_with("Escape hatch: "))
        );
        assert_eq!(tools["dup"].description.as_deref(), Some("POST /a"));
    }

    #[tokio::test]
    async fn the_name_without_an_operation_id_is_sanitized_method_and_path() {
        let spec = json!({"paths": {"/repos/{owner}": {"get": {}}}});
        let tools = tools_of(spec).await;
        let names: Vec<&String> = tools.keys().collect();
        assert_eq!(names, ["request", "get_reposowner"]);
    }

    #[tokio::test]
    async fn the_description_falls_back_from_summary_to_description_to_method_and_path() {
        let spec = json!({"paths": {"/p": {
            "get": {"summary": "S", "description": "D"},
            "put": {"summary": "", "description": "D"},
            "post": {"summary": "", "description": ""}
        }}});
        let tools = tools_of(spec).await;
        assert_eq!(tools["get_p"].description.as_deref(), Some("S"));
        assert_eq!(tools["put_p"].description.as_deref(), Some("D"));
        assert_eq!(tools["post_p"].description.as_deref(), Some("POST /p"));
    }

    #[tokio::test]
    async fn methods_are_derived_in_http_method_order() {
        let spec = json!({"paths": {"/p": {
            "head": {}, "get": {}, "options": {}, "delete": {}, "patch": {}, "post": {}, "put": {}
        }}});
        let tools = tools_of(spec).await;
        let names: Vec<&String> = tools.keys().skip(1).collect();
        assert_eq!(
            names,
            [
                "get_p",
                "put_p",
                "post_p",
                "delete_p",
                "patch_p",
                "options_p",
                "head_p"
            ]
        );
    }

    #[tokio::test]
    async fn a_ref_cycle_gives_an_open_object() {
        let components = json!({"schemas": {
            "A": {"type": "object", "properties": {"b": {"$ref": "#/components/schemas/A"}}}
        }});
        let body = body_of(json!({"$ref": "#/components/schemas/A"}), components).await;
        assert_eq!(
            body,
            json!({"type": "object", "properties": {"b": {"type": "object"}}})
        );
    }

    #[tokio::test]
    async fn an_external_or_unresolvable_ref_gives_an_open_object() {
        let open = json!({"type": "object"});
        for reference in [
            "other.json#/x",
            "#",
            "#/components/missing",
            "#/components/schemas/Name/type/deeper",
        ] {
            let components = json!({"schemas": {"Name": {"type": "string"}}});
            assert_eq!(body_of(json!({"$ref": reference}), components).await, open);
        }
    }

    #[tokio::test]
    async fn pointer_escapes_are_decoded() {
        let components = json!({"a/b": {"type": "string"}, "c~d": {"type": "number"},
            "x~1y": {"type": "boolean"}});
        assert_eq!(
            body_of(json!({"$ref": "#/components/a~1b"}), components.clone()).await,
            json!({"type": "string"})
        );
        assert_eq!(
            body_of(json!({"$ref": "#/components/c~0d"}), components.clone()).await,
            json!({"type": "number"})
        );
        // `~01` is `~1` (the `~0` is decoded last), not `/`.
        assert_eq!(
            body_of(json!({"$ref": "#/components/x~01y"}), components).await,
            json!({"type": "boolean"})
        );
    }

    #[tokio::test]
    async fn items_additional_properties_and_all_of_are_resolved() {
        let components = json!({"schemas": {"S": {"type": "string"}}});
        let r = json!({"$ref": "#/components/schemas/S"});
        let body = body_of(
            json!({
                "type": "array", "items": r, "additionalProperties": r,
                "allOf": [r, true], "oneOf": [r], "anyOf": [r],
                "not": r, "properties": {"p": r}
            }),
            components,
        )
        .await;
        let s = json!({"type": "string"});
        assert_eq!(body["items"], s);
        assert_eq!(body["additionalProperties"], s);
        assert_eq!(body["allOf"], json!([s, true]));
        assert_eq!(body["oneOf"], json!([s]));
        assert_eq!(body["anyOf"], json!([s]));
        assert_eq!(body["properties"]["p"], s);
        // Only the listed keywords are walked.
        assert_eq!(body["not"], r);
    }

    #[tokio::test]
    async fn tuple_items_and_boolean_additional_properties_are_untouched() {
        let r = json!({"$ref": "#/components/schemas/S"});
        let components = json!({"schemas": {"S": {"type": "string"}}});
        let body = body_of(
            json!({"items": [r], "additionalProperties": false}),
            components,
        )
        .await;
        assert_eq!(body, json!({"items": [r], "additionalProperties": false}));
    }

    #[tokio::test]
    async fn sibling_keys_next_to_a_ref_are_dropped() {
        let components = json!({"schemas": {"S": {"type": "string"}}});
        let body = body_of(
            json!({"$ref": "#/components/schemas/S", "description": "lost"}),
            components,
        )
        .await;
        assert_eq!(body, json!({"type": "string"}));
    }

    #[tokio::test]
    async fn the_same_ref_in_two_sibling_branches_is_resolved_twice() {
        let components = json!({"schemas": {"S": {"type": "string"}}});
        let r = json!({"$ref": "#/components/schemas/S"});
        let body = body_of(json!({"properties": {"a": r, "b": r}}), components).await;
        assert_eq!(
            body["properties"],
            json!({"a": {"type": "string"}, "b": {"type": "string"}})
        );
    }

    #[tokio::test]
    async fn a_parameter_description_is_merged_keeping_an_existing_one() {
        let spec = json!({"paths": {"/p": {"get": {"operationId": "op", "parameters": [
            {"name": "a", "in": "query", "description": "from param", "schema": {"type": "string"}},
            {"name": "b", "in": "query", "description": "from param", "schema": {"type": "string", "description": "own", "format": "x"}},
            {"name": "c", "in": "query", "description": "from param"},
            {"name": "d", "in": "query", "schema": {"type": "string"}}
        ]}}}});
        let tools = tools_of(spec).await;
        let p = &schema_of(&tools, "op")["properties"];
        assert_eq!(
            p["a"],
            json!({"type": "string", "description": "from param"})
        );
        // Which keys are there is the contract; their order is only kept with
        // the `preserve-order` feature, so compare them sorted.
        let mut b: Vec<&String> = p["b"].as_object().expect("b").keys().collect();
        b.sort();
        assert_eq!(b, ["description", "format", "type"]);
        assert_eq!(p["b"]["description"], "own");
        assert_eq!(p["c"], json!({"description": "from param"}));
        assert_eq!(p["d"], json!({"type": "string"}));
    }

    #[tokio::test]
    async fn a_parameter_named_body_is_overwritten_by_the_body_schema() {
        let spec = json!({"paths": {"/p": {"post": {"operationId": "op",
            "parameters": [{"name": "body", "in": "query", "schema": {"type": "string"}}],
            "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object"}}}}
        }}}});
        let tools = tools_of(spec).await;
        let schema = schema_of(&tools, "op");
        assert_eq!(schema["properties"]["body"], json!({"type": "object"}));
        assert_eq!(schema["required"], json!(["body"]));
    }

    #[tokio::test]
    async fn null_and_false_argument_values_are_passed_on() {
        let spec = json!({"paths": {"/p/{id}": {"get": {"operationId": "op", "parameters": [
            {"name": "id", "in": "path"}, {"name": "q", "in": "query"},
            {"name": "flag", "in": "query"}, {"name": "h", "in": "header"}
        ]}}}});
        let api = Api::new(spec);
        let recorded = api.calls.clone();
        let host = OpenApiConnectorHost::new(api);
        host.execute_tool(
            "op",
            Some(json!({"id": null, "q": null, "flag": false, "h": false, "body": null})),
            None,
        )
        .await
        .expect("op");
        let call = calls(&recorded).remove(0);
        assert_eq!(call.path, "/p/null");
        assert_eq!(
            call.params,
            json!({"q": null, "flag": false}).as_object().cloned()
        );
        assert_eq!(call.headers, json!({"h": "false"}).as_object().cloned());
        assert_eq!(call.body, Some(Value::Null));
    }

    #[tokio::test]
    async fn header_and_query_values_are_routed_and_stringified_as_specified() {
        let spec = json!({"paths": {"/p": {"get": {"operationId": "op", "parameters": [
            {"name": "X-Id", "in": "header"}, {"name": "tags", "in": "query"},
            {"name": "n", "in": "header"}, {"name": "list", "in": "header"}
        ]}}}});
        let api = Api::new(spec);
        let recorded = api.calls.clone();
        let host = OpenApiConnectorHost::new(api);
        host.execute_tool(
            "op",
            Some(json!({"X-Id": "abc", "tags": ["a", "b"], "n": 1.5, "list": [1, null, 2]})),
            None,
        )
        .await
        .expect("op");
        let call = calls(&recorded).remove(0);
        assert_eq!(
            call.params,
            json!({"tags": ["a", "b"]}).as_object().cloned()
        );
        assert_eq!(
            call.headers,
            json!({"X-Id": "abc", "n": "1.5", "list": "1,,2"})
                .as_object()
                .cloned()
        );
        assert_eq!(call.body, None);
    }

    #[tokio::test]
    async fn cookie_parameters_are_ignored() {
        let spec = json!({"paths": {"/p": {"get": {"operationId": "op", "parameters": [
            {"name": "session", "in": "cookie"}
        ]}}}});
        let api = Api::new(spec);
        let recorded = api.calls.clone();
        let host = OpenApiConnectorHost::new(api);
        host.execute_tool("op", Some(json!({"session": "s"})), None)
            .await
            .expect("op");
        assert_eq!(
            calls(&recorded)[0],
            OpenApiRequestOptions {
                path: "/p".into(),
                method: Some("GET".into()),
                params: None,
                body: None,
                headers: None,
            }
        );
    }

    #[tokio::test]
    async fn only_the_first_placeholder_is_replaced_and_values_are_encoded() {
        let spec = json!({"paths": {"/a/{x}/b/{x}": {"get": {"operationId": "op", "parameters": [
            {"name": "x", "in": "path"}
        ]}}}});
        let api = Api::new(spec);
        let recorded = api.calls.clone();
        let host = OpenApiConnectorHost::new(api);
        host.execute_tool("op", Some(json!({"x": "a/b c?é"})), None)
            .await
            .expect("op");
        assert_eq!(calls(&recorded)[0].path, "/a/a%2Fb%20c%3F%C3%A9/b/{x}");
    }

    #[tokio::test]
    async fn the_request_tool_passes_options_through_and_rejects_malformed_ones() {
        let api = Api::new(repo_spec());
        let recorded = api.calls.clone();
        let host = OpenApiConnectorHost::new(api);
        let out = host
            .execute_tool(
                "request",
                Some(json!({"path": "/x", "method": "PUT", "params": {"a": 1},
                    "body": null, "headers": {"h": "v"}})),
                None,
            )
            .await;
        assert_eq!(out, Ok(json!({"ok": true})));
        let call = calls(&recorded).remove(0);
        assert_eq!(call.body, Some(Value::Null));
        assert_eq!(call.method.as_deref(), Some("PUT"));
        for bad in [Some(json!({"method": "GET"})), Some(json!("x")), None] {
            let err = host
                .execute_tool("request", bad, None)
                .await
                .expect_err("bad");
            assert!(err.starts_with("Invalid arguments for request: "), "{err}");
        }
        assert_eq!(calls(&recorded).len(), 1);
    }

    #[tokio::test]
    async fn the_request_tool_schema_is_copied_exactly() {
        let tools = tools_of(json!({})).await;
        assert_eq!(
            schema_of(&tools, "request"),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "method": {"type": "string"},
                    "params": {"type": "object", "additionalProperties": true},
                    "body": {},
                    "headers": {"type": "object", "additionalProperties": {"type": "string"}}
                },
                "required": ["path"]
            })
        );
    }

    #[tokio::test]
    async fn a_null_schema_is_the_v8_type_error() {
        let spec = json!({"paths": {"/p": {"get": {"operationId": "op", "parameters": [
            {"name": "a", "in": "query", "schema": null}
        ]}}}});
        let host = OpenApiConnectorHost::new(Api::new(spec));
        assert_eq!(
            host.tools().await.err(),
            Some("Cannot read properties of null (reading '$ref')".to_string())
        );
        let spec = body_spec(json!({"$ref": "#/components/n"}), json!({"n": null}));
        let host = OpenApiConnectorHost::new(Api::new(spec));
        assert_eq!(
            host.describe().await.err(),
            Some("Cannot read properties of null (reading '$ref')".to_string())
        );
    }

    #[tokio::test]
    async fn odd_specs_count_as_empty() {
        for spec in [
            json!({}),
            json!({"paths": null}),
            json!({"paths": []}),
            json!({"paths": {"/p": null, "/q": "x"}}),
            json!({"paths": {"/p": {"get": "no"}}}),
        ] {
            let tools = tools_of(spec).await;
            let names: Vec<&String> = tools.keys().collect();
            assert_eq!(names, ["request"]);
        }
        let spec = json!({"paths": {"/p": {"get": {"operationId": "op", "parameters": {"a": 1}}}}});
        let tools = tools_of(spec).await;
        assert_eq!(
            schema_of(&tools, "op"),
            json!({"type": "object", "properties": {}})
        );
    }

    #[tokio::test]
    async fn the_host_works_as_a_dyn_codemode_connector() {
        let connector: Arc<dyn CodemodeConnector> =
            Arc::new(OpenApiConnectorHost::new(Api::new(repo_spec())));
        assert_eq!(connector.name(), "repoApi");
        let out = connector
            .execute_tool("getRepo", Some(json!({"owner": "o", "repo": "r"})), None)
            .await;
        assert_eq!(out, Ok(json!({"ok": true})));
    }
}
