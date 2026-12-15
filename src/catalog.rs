//! The tool catalog: every tool a script can call, under its namespace, with
//! search and TypeScript-style signatures for the model.
//!
//! MCP tool names become JavaScript identifiers (`list-issues` becomes
//! `list_issues`); the catalog remembers the original name for the call.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Map, Value};

/// Namespaces ptc defines itself; an MCP server can't take these names.
pub const RESERVED: &[&str] = &[
    "cli",
    "scripts",
    "console",
    "ptc",
    "args",
    "globalThis",
    "JSON",
    "Math",
];

/// One callable tool.
#[derive(Debug, Clone)]
pub struct ToolEntry {
    /// The namespace scripts use, e.g. `github`.
    pub namespace: String,
    /// The JavaScript name, e.g. `create_issue`.
    pub js_name: String,
    /// The server's configured name, for the call.
    pub server: String,
    /// The tool's name on its server.
    pub original: String,
    /// The tool's description.
    pub description: String,
    /// JSON Schema of the arguments.
    pub input_schema: Value,
    /// JSON Schema of the result, if the server declares one.
    pub output_schema: Option<Value>,
}

impl ToolEntry {
    /// `namespace.js_name`.
    pub fn path(&self) -> String {
        format!("{}.{}", self.namespace, self.js_name)
    }
}

/// All tools, plus servers that failed to connect.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    /// Tools keyed by `namespace.js_name`.
    pub tools: BTreeMap<String, ToolEntry>,
    /// Servers that couldn't be reached, with the reason.
    pub unavailable: BTreeMap<String, String>,
    /// Servers switched off with `disabled = true` in ptc's config.
    pub disabled: Vec<String>,
}

/// Turns any name into a valid JavaScript identifier.
pub fn js_ident(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// The namespace for a configured server name, avoiding ptc's own names.
pub fn namespace_for(server: &str) -> String {
    let ns = js_ident(server);
    if RESERVED.contains(&ns.as_str()) {
        format!("{ns}_mcp")
    } else {
        ns
    }
}

impl Catalog {
    /// Adds a server's tools under its namespace.
    pub fn add_server(&mut self, server: &str, tools: Vec<(String, String, Value, Option<Value>)>) {
        let namespace = namespace_for(server);
        for (original, description, input_schema, output_schema) in tools {
            let mut js_name = js_ident(&original);
            // Two tools that sanitize to the same name keep both, numbered.
            let mut n = 2;
            while self.tools.contains_key(&format!("{namespace}.{js_name}")) {
                js_name = format!("{}_{n}", js_ident(&original));
                n += 1;
            }
            let entry = ToolEntry {
                namespace: namespace.clone(),
                js_name,
                server: server.to_string(),
                original,
                description,
                input_schema,
                output_schema,
            };
            self.tools.insert(entry.path(), entry);
        }
    }

    /// Looks a tool up by namespace and JavaScript name.
    pub fn get(&self, namespace: &str, js_name: &str) -> Option<&ToolEntry> {
        self.tools.get(&format!("{namespace}.{js_name}"))
    }

    /// Namespace → its tools' JavaScript names, for the script prelude.
    pub fn manifest(&self) -> BTreeMap<String, Vec<String>> {
        let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for t in self.tools.values() {
            m.entry(t.namespace.clone())
                .or_default()
                .push(t.js_name.clone());
        }
        m
    }

    /// Ranks tools against a free-text query. An empty query lists namespaces.
    pub fn search(&self, query: &str, limit: usize) -> String {
        let words: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        let mut out = String::new();
        if words.is_empty() {
            let _ = writeln!(
                out,
                "Namespaces (search with a query, then `describe` the tools you need):"
            );
            for (ns, tools) in self.manifest() {
                let _ = writeln!(out, "- {ns}: {} tools", tools.len());
            }
            let _ = writeln!(
                out,
                "- cli: any command on PATH, e.g. cli.git([\"status\"]) or cli.sh(\"ls | wc -l\")"
            );
            let _ = writeln!(
                out,
                "- scripts: saved scripts, e.g. scripts.my_script({{...}})"
            );
            self.write_unavailable(&mut out);
            for server in &self.disabled {
                let _ = writeln!(
                    out,
                    "! {server} is disabled in ptc's config (disabled = true); remove that line to use it"
                );
            }
            return out;
        }
        let mut scored: Vec<(usize, &ToolEntry)> = self
            .tools
            .values()
            .filter_map(|t| {
                let name = t.path().to_lowercase();
                let desc = t.description.to_lowercase();
                let score: usize = words
                    .iter()
                    .map(|w| {
                        if name.contains(w.as_str()) {
                            3
                        } else if desc.contains(w.as_str()) {
                            1
                        } else {
                            0
                        }
                    })
                    .sum();
                (score > 0).then_some((score, t))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path().cmp(&b.1.path())));
        if scored.is_empty() {
            let _ = writeln!(
                out,
                "No tools match \"{query}\". Search with an empty query to list namespaces."
            );
        }
        for (_, t) in scored.iter().take(limit) {
            let _ = writeln!(out, "- {}: {}", t.path(), first_line(&t.description));
        }
        if scored.len() > limit {
            let _ = writeln!(out, "({} more; narrow the query)", scored.len() - limit);
        }
        self.write_unavailable(&mut out);
        out
    }

    fn write_unavailable(&self, out: &mut String) {
        for (server, why) in &self.unavailable {
            let _ = writeln!(out, "! {server} is unavailable: {why}");
        }
    }

    /// TypeScript-style signatures for tools (`ns.tool`) or whole namespaces (`ns`).
    pub fn describe(&self, names: &[String]) -> String {
        let mut out = String::new();
        for name in names {
            let name = name.trim().trim_end_matches("()");
            let matches: Vec<&ToolEntry> = if name.contains('.') {
                self.tools.get(name).into_iter().collect()
            } else {
                self.tools
                    .values()
                    .filter(|t| t.namespace == name)
                    .collect()
            };
            if matches.is_empty() {
                let _ = writeln!(out, "// {name}: no such tool or namespace\n");
            }
            for t in matches {
                out.push_str(&signature(t));
                out.push('\n');
            }
        }
        out
    }
}

fn first_line(s: &str) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() > 160 {
        format!("{}…", line.chars().take(160).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Renders one tool as a commented TypeScript declaration.
pub fn signature(t: &ToolEntry) -> String {
    let mut out = String::new();
    if !t.description.trim().is_empty() {
        out.push_str(&doc_comment(&t.description, ""));
    }
    let root = &t.input_schema;
    let args = ts_type(root, root, 0, "");
    let ret = match &t.output_schema {
        Some(s) => ts_type(s, s, 0, ""),
        None => "unknown".to_string(),
    };
    let _ = writeln!(out, "{}(args: {args}): Promise<{ret}>", t.path());
    out
}

fn doc_comment(text: &str, indent: &str) -> String {
    let text = text.trim().replace("*/", "*\\/");
    if !text.contains('\n') {
        return format!("{indent}/** {text} */\n");
    }
    let mut s = format!("{indent}/**\n");
    for line in text.lines() {
        let _ = writeln!(s, "{indent} * {}", line.trim_end());
    }
    let _ = writeln!(s, "{indent} */");
    s
}

const MAX_DEPTH: usize = 8;

/// Converts a JSON Schema into a TypeScript type expression.
pub fn ts_type(schema: &Value, root: &Value, depth: usize, indent: &str) -> String {
    if depth > MAX_DEPTH {
        return "unknown".into();
    }
    let Some(obj) = schema.as_object() else {
        return if schema == &Value::Bool(false) {
            "never".into()
        } else {
            "unknown".into()
        };
    };
    if let Some(r) = obj.get("$ref").and_then(|r| r.as_str()) {
        return match resolve_ref(root, r) {
            Some(target) => ts_type(target, root, depth + 1, indent),
            None => "unknown".into(),
        };
    }
    if let Some(c) = obj.get("const") {
        return literal(c);
    }
    if let Some(values) = obj.get("enum").and_then(|e| e.as_array()) {
        return values.iter().map(literal).collect::<Vec<_>>().join(" | ");
    }
    for (key, sep) in [("anyOf", " | "), ("oneOf", " | "), ("allOf", " & ")] {
        if let Some(options) = obj.get(key).and_then(|o| o.as_array()) {
            let parts: Vec<String> = options
                .iter()
                .map(|o| ts_type(o, root, depth + 1, indent))
                .collect();
            return parts.join(sep);
        }
    }
    match obj.get("type") {
        Some(Value::Array(types)) => types
            .iter()
            .filter_map(|t| t.as_str())
            .map(|t| {
                let mut single = obj.clone();
                single.insert("type".into(), Value::String(t.into()));
                ts_type(&Value::Object(single), root, depth + 1, indent)
            })
            .collect::<Vec<_>>()
            .join(" | "),
        Some(Value::String(t)) => match t.as_str() {
            "string" => "string".into(),
            "number" | "integer" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => array_type(obj, root, depth, indent),
            "object" => object_type(obj, root, depth, indent),
            _ => "unknown".into(),
        },
        _ if obj.contains_key("properties") => object_type(obj, root, depth, indent),
        _ if obj.contains_key("items") => array_type(obj, root, depth, indent),
        _ => "unknown".into(),
    }
}

fn array_type(obj: &Map<String, Value>, root: &Value, depth: usize, indent: &str) -> String {
    match obj.get("items") {
        Some(items) => {
            let inner = ts_type(items, root, depth + 1, indent);
            if inner.contains(' ') || inner.contains('\n') {
                format!("Array<{inner}>")
            } else {
                format!("{inner}[]")
            }
        }
        None => "unknown[]".into(),
    }
}

fn object_type(obj: &Map<String, Value>, root: &Value, depth: usize, indent: &str) -> String {
    let props = obj.get("properties").and_then(|p| p.as_object());
    let required: Vec<&str> = obj
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let extra = match obj.get("additionalProperties") {
        Some(Value::Bool(false)) => None,
        Some(Value::Object(_)) => Some(ts_type(
            &obj["additionalProperties"],
            root,
            depth + 1,
            indent,
        )),
        _ if props.is_none_or(|p| p.is_empty()) => Some("unknown".to_string()),
        _ => None,
    };
    let Some(props) = props.filter(|p| !p.is_empty()) else {
        return match extra {
            Some(t) => format!("Record<string, {t}>"),
            None => "{}".into(),
        };
    };
    let inner = format!("{indent}  ");
    let mut s = String::from("{\n");
    for (name, prop) in props {
        if let Some(d) = prop.get("description").and_then(|d| d.as_str()) {
            s.push_str(&doc_comment(d, &inner));
        }
        let key = if js_ident(name) == *name {
            name.clone()
        } else {
            format!("{name:?}")
        };
        let optional = if required.contains(&name.as_str()) {
            ""
        } else {
            "?"
        };
        let _ = writeln!(
            s,
            "{inner}{key}{optional}: {};",
            ts_type(prop, root, depth + 1, &inner)
        );
    }
    if let Some(t) = extra {
        let _ = writeln!(s, "{inner}[key: string]: {t};");
    }
    let _ = write!(s, "{indent}}}");
    s
}

fn resolve_ref<'a>(root: &'a Value, r: &str) -> Option<&'a Value> {
    let path = r.strip_prefix("#/")?;
    path.split('/').try_fold(root, |v, part| {
        v.get(part.replace("~1", "/").replace("~0", "~"))
    })
}

fn literal(v: &Value) -> String {
    match v {
        Value::String(s) => format!("{s:?}"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_an_object_schema_as_typescript() {
        let schema = json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string", "description": "Repository owner"},
                "state": {"enum": ["open", "closed"]},
                "labels": {"type": "array", "items": {"type": "string"}},
                "limit": {"type": ["integer", "null"]}
            },
            "required": ["owner"]
        });
        let ts = ts_type(&schema, &schema, 0, "");
        assert!(ts.contains("/** Repository owner */"));
        assert!(ts.contains("owner: string;"));
        assert!(ts.contains("state?: \"open\" | \"closed\";"));
        assert!(ts.contains("labels?: string[];"));
        assert!(ts.contains("limit?: number | null;"));
    }

    #[test]
    fn resolves_local_refs_and_stops_on_cycles() {
        let schema = json!({
            "type": "object",
            "properties": {"node": {"$ref": "#/$defs/Node"}},
            "$defs": {"Node": {"type": "object", "properties": {"next": {"$ref": "#/$defs/Node"}}}}
        });
        let ts = ts_type(&schema, &schema, 0, "");
        assert!(ts.contains("next?:"));
        assert!(ts.contains("unknown"));
    }

    #[test]
    fn sanitizes_names_and_avoids_reserved_namespaces() {
        assert_eq!(js_ident("list-issues"), "list_issues");
        assert_eq!(js_ident("2fa"), "_2fa");
        assert_eq!(namespace_for("cli"), "cli_mcp");
        assert_eq!(namespace_for("git-hub"), "git_hub");
    }

    #[test]
    fn search_ranks_name_matches_first() {
        let mut c = Catalog::default();
        c.add_server(
            "github",
            vec![
                (
                    "create_issue".into(),
                    "Create a new issue".into(),
                    json!({}),
                    None,
                ),
                (
                    "list_prs".into(),
                    "List pull requests, including issue links".into(),
                    json!({}),
                    None,
                ),
            ],
        );
        let out = c.search("issue", 10);
        let first = out.lines().next().unwrap();
        assert!(first.contains("github.create_issue"), "{out}");
    }
}
