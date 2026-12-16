//! Port of packages/codemode/src/connectors/describe.ts (codemode 0.5.9, 4d40001).
//!
//! Connector and snippet docs rendering — derives TypeScript documentation from
//! connector descriptors on demand. Also renders snippet source.

use super::types::{ConnectorDescription, DescribeKind, DescribeOutput};
use crate::js::{js_trim, replace_first};
use crate::json_schema_types::{JsonSchemaToolDescriptors, generate_types_from_json_schema};
use crate::snippet::Snippet;
use crate::utils::sanitize_tool_name;

fn render_connector_types(
    connector_name: &str,
    instructions: Option<&str>,
    descriptors: &JsonSchemaToolDescriptors,
) -> String {
    // Rust port: `replace` with a string replacement is `replace_first`, which
    // follows the same `$&`-style patterns, so a `$` in a name behaves alike.
    let types = replace_first(
        &generate_types_from_json_schema(descriptors),
        "declare const codemode",
        &format!("declare const {}", sanitize_tool_name(connector_name)),
    );
    // `[instructions, types].filter(Boolean).join("\n\n")`: an empty string is
    // falsy, so empty instructions are dropped too.
    [instructions, Some(types.as_str())]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_method_types(method_name: &str, descriptors: &JsonSchemaToolDescriptors) -> String {
    let Some(descriptor) = descriptors.get(method_name) else {
        return String::new();
    };
    let mut one = JsonSchemaToolDescriptors::new();
    one.insert(method_name.to_string(), descriptor.clone());
    let generated = generate_types_from_json_schema(&one);
    // Rust port: the marker is always present in the generated text, so
    // `indexOf` never gives -1 (which would make `slice(0, -1)` drop the last
    // character). If it were missing, keep everything.
    let end = generated
        .find("declare const codemode")
        .unwrap_or(generated.len());
    js_trim(&generated[..end]).to_string()
}

pub fn describe_target(
    target: &str,
    descriptions: &[ConnectorDescription],
    snippets: Option<&[Snippet]>,
) -> DescribeOutput {
    // Check snippets first
    if let Some(snippets) = snippets
        && let Some(snippet) = snippets.iter().find(|s| s.name == target)
    {
        let parts = [
            snippet.description.clone(),
            format!("```ts\n{}\n```", snippet.code),
        ];
        return DescribeOutput {
            path: snippet.name.clone(),
            description: Some(snippet.description.clone()),
            requires_approval: None,
            types: parts.join("\n\n"),
            kind: DescribeKind::Snippet,
        };
    }

    // Rust port: `target.split(".", 2)` keeps only the first two parts (it
    // truncates, it does not rejoin), so "a.b.c" gives "a" and "b". Without a
    // dot the second part is `undefined`: `None`.
    let (maybe_connector, maybe_method) = if target.contains('.') {
        let mut parts = target.split('.');
        (parts.next().unwrap_or(target), parts.next())
    } else {
        (target, None)
    };

    let connector = descriptions.iter().find(|d| d.name == maybe_connector);

    // Connector-level describe: an empty method (target "conn.") is falsy.
    if let Some(connector) = connector
        && maybe_method.is_none_or(str::is_empty)
    {
        return DescribeOutput {
            path: connector.name.clone(),
            description: connector.instructions.clone(),
            requires_approval: None,
            types: render_connector_types(
                &connector.name,
                connector.instructions.as_deref(),
                &connector.descriptors,
            ),
            kind: DescribeKind::Connector,
        };
    }

    // Method-level describe
    let candidates: Vec<&ConnectorDescription> = match connector {
        Some(connector) => vec![connector],
        None => descriptions.iter().collect(),
    };
    // `??` keeps an empty string.
    let method_name = maybe_method.unwrap_or(target);

    // Rust port: TypeScript reads `descriptors[methodName]` on a plain object,
    // so "constructor", "toString" or "__proto__" would find the prototype's
    // member; here only the descriptors' own names are found.
    for candidate in candidates {
        if let Some(descriptor) = candidate.descriptors.get(method_name) {
            let requires_approval = candidate
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(method_name))
                .and_then(|annotation| annotation.requires_approval)
                .unwrap_or(false);
            return DescribeOutput {
                path: format!("{}.{}", candidate.name, method_name),
                description: descriptor.description.clone(),
                requires_approval: requires_approval.then_some(true),
                types: render_method_types(method_name, &candidate.descriptors),
                kind: DescribeKind::Method,
            };
        }
    }

    DescribeOutput {
        path: target.to_string(),
        description: None,
        requires_approval: None,
        types: format!("\"{target}\" not found."),
        kind: DescribeKind::Method,
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use serde_json::json;

    use super::*;
    use crate::connectors::types::ToolAnnotations;
    use crate::json_schema_types::JsonSchemaToolDescriptor;

    // Rust port: extra tests (not in describe.test.ts; the TypeScript has none)

    fn connector(
        name: &str,
        instructions: Option<&str>,
        methods: &[(&str, &str)],
        approval: &[&str],
    ) -> ConnectorDescription {
        let mut descriptors = JsonSchemaToolDescriptors::new();
        for (method, description) in methods {
            descriptors.insert(
                method.to_string(),
                JsonSchemaToolDescriptor {
                    description: Some(description.to_string()),
                    input_schema: json!({
                        "type": "object",
                        "properties": {"title": {"type": "string"}}
                    }),
                    output_schema: None,
                },
            );
        }
        let annotations: IndexMap<String, ToolAnnotations> = approval
            .iter()
            .map(|m| {
                (
                    m.to_string(),
                    ToolAnnotations {
                        requires_approval: Some(true),
                        replay: None,
                    },
                )
            })
            .collect();
        ConnectorDescription {
            name: name.to_string(),
            instructions: instructions.map(str::to_string),
            descriptors,
            annotations: Some(annotations),
        }
    }

    fn items() -> ConnectorDescription {
        connector(
            "items",
            Some("Use items carefully."),
            &[
                ("listItems", "List all items."),
                ("createItem", "Create an item."),
            ],
            &["createItem"],
        )
    }

    fn other() -> ConnectorDescription {
        connector(
            "other",
            None,
            &[("listItems", "Other list."), ("ping", "Ping.")],
            &[],
        )
    }

    fn snippet() -> Snippet {
        Snippet {
            name: "items".to_string(),
            description: "Nightly report".to_string(),
            code: "async () => 1".to_string(),
            saved_at: 0,
            input_schema: None,
            connectors: None,
        }
    }

    #[test]
    fn connector_level_describe_renames_the_declaration() {
        let out = describe_target("items", &[items(), other()], None);
        assert_eq!(out.kind, DescribeKind::Connector);
        assert_eq!(out.path, "items");
        assert_eq!(out.description.as_deref(), Some("Use items carefully."));
        assert!(
            out.types.starts_with("Use items carefully.\n\n"),
            "{}",
            out.types
        );
        assert!(out.types.contains("declare const items"), "{}", out.types);
        assert!(
            !out.types.contains("declare const codemode"),
            "{}",
            out.types
        );
        assert_eq!(out.requires_approval, None);
    }

    #[test]
    fn instructions_are_only_prepended_when_not_empty() {
        let bare = describe_target("other", &[items(), other()], None);
        assert_eq!(bare.description, None);
        assert!(bare.types.starts_with("type "), "{}", bare.types);
        assert!(!bare.types.starts_with("\n"));

        let empty = connector("e", Some(""), &[("m", "M")], &[]);
        let out = describe_target("e", &[empty], None);
        // `description` keeps the empty string; `types` drops it.
        assert_eq!(out.description.as_deref(), Some(""));
        assert!(!out.types.starts_with("\n"), "{:?}", out.types);
        assert!(out.types.contains("declare const e"));
    }

    #[test]
    fn method_level_with_a_connector_prefix() {
        let out = describe_target("items.createItem", &[items(), other()], None);
        assert_eq!(out.kind, DescribeKind::Method);
        assert_eq!(out.path, "items.createItem");
        assert_eq!(out.description.as_deref(), Some("Create an item."));
        assert_eq!(out.requires_approval, Some(true));
        assert!(out.types.contains("CreateItemInput"), "{}", out.types);
        assert!(!out.types.contains("declare const"), "{}", out.types);
        assert_eq!(out.types, out.types.trim());

        let read = describe_target("items.listItems", &[items(), other()], None);
        assert_eq!(read.requires_approval, None);
    }

    #[test]
    fn a_bare_method_name_finds_the_first_connector_that_has_it() {
        let out = describe_target("listItems", &[items(), other()], None);
        assert_eq!(out.path, "items.listItems");
        let out = describe_target("listItems", &[other(), items()], None);
        assert_eq!(out.path, "other.listItems");
        assert_eq!(out.description.as_deref(), Some("Other list."));
        let out = describe_target("ping", &[items(), other()], None);
        assert_eq!(out.path, "other.ping");
    }

    #[test]
    fn an_unknown_connector_prefix_still_finds_the_method_by_name() {
        let out = describe_target("foo.ping", &[items(), other()], None);
        assert_eq!(out.path, "other.ping");
        assert_eq!(out.kind, DescribeKind::Method);
    }

    #[test]
    fn snippets_are_checked_first() {
        // A snippet named like a connector wins over it.
        let out = describe_target("items", &[items()], Some(&[snippet()]));
        assert_eq!(out.kind, DescribeKind::Snippet);
        assert_eq!(out.path, "items");
        assert_eq!(out.description.as_deref(), Some("Nightly report"));
        assert_eq!(out.types, "Nightly report\n\n```ts\nasync () => 1\n```");
    }

    #[test]
    fn not_found_text() {
        let out = describe_target("nope", &[items()], None);
        assert_eq!(out.path, "nope");
        assert_eq!(out.description, None);
        assert_eq!(out.types, "\"nope\" not found.");
        assert_eq!(out.kind, DescribeKind::Method);
        let out = describe_target("items.nope", &[items()], None);
        assert_eq!(out.types, "\"items.nope\" not found.");
        assert_eq!(out.path, "items.nope");
        let out = describe_target("", &[], None);
        assert_eq!(out.types, "\"\" not found.");
    }

    #[test]
    fn split_with_a_limit_truncates_extra_parts() {
        // "items.createItem.extra".split(".", 2) is ["items", "createItem"].
        let out = describe_target("items.createItem.extra", &[items()], None);
        assert_eq!(out.path, "items.createItem");
        assert_eq!(out.kind, DescribeKind::Method);
    }

    #[test]
    fn a_trailing_dot_describes_the_connector() {
        let out = describe_target("items.", &[items()], None);
        assert_eq!(out.kind, DescribeKind::Connector);
        assert_eq!(out.path, "items");
        // With no such connector, "" is a method name that does not exist.
        let out = describe_target("nope.", &[items()], None);
        assert_eq!(out.types, "\"nope.\" not found.");
    }

    #[test]
    fn prototype_names_are_not_found() {
        for name in ["constructor", "toString", "__proto__", "items.constructor"] {
            let out = describe_target(name, &[items()], None);
            assert_eq!(out.types, format!("\"{name}\" not found."));
        }
    }

    #[test]
    fn a_dollar_in_a_connector_name_follows_replacement_patterns() {
        // `sanitize_tool_name` keeps `$` and drops `&`, so a lone `$` stays.
        let dollar = connector("a$b", None, &[("m", "M")], &[]);
        let out = describe_target("a$b", &[dollar], None);
        assert!(out.types.contains("declare const a$b:"), "{}", out.types);
        // `$$` in a JavaScript replacement string is one `$`, so
        // `.replace(.., "declare const a$$b")` writes `a$b`.
        let double = connector("a$$b", None, &[("m", "M")], &[]);
        let out = describe_target("a$$b", &[double], None);
        assert!(out.types.contains("declare const a$b:"), "{}", out.types);
        assert!(!out.types.contains("a$$b"), "{}", out.types);
        assert_eq!(out.path, "a$$b");
    }
}
