//! Port of packages/codemode/src/normalize.ts (codemode 0.5.9, 4d40001).
//!
//! `normalize_code` turns whatever the model wrote into one async arrow
//! function: it strips markdown fences, passes arrow functions through, unwraps
//! `export default`, auto-calls a lone named function, and returns the value of
//! a trailing expression.
//!
//! Rust port: acorn is replaced by the oxc parser, parsed as a module (`.mjs`).
//! oxc's early errors differ a little from acorn's: oxc's parser leaves some
//! checks (duplicate bindings, undefined exports, labels, `break` outside a
//! loop, and the like) to its semantic pass, which is not run here, so a few
//! programs acorn rejects parse fine here and vice versa. Such a program gets
//! the "last statement" treatment instead of the plain wrap in the catch branch.

use oxc_allocator::Allocator;
use oxc_ast::ast::{ExportDefaultDeclarationKind, Expression, Statement};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType};

/// JavaScript's whitespace set: what `String.prototype.trim` removes and what
/// regex `\s` matches.
// Rust port: this is not `char::is_whitespace`, which also takes U+0085 and
// leaves out U+FEFF.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// The language tags the fence regex accepts, in its order. The empty tag
/// (the `?` of the optional group) is tried last.
const FENCE_TAGS: [&str; 7] = ["js", "javascript", "typescript", "ts", "tsx", "jsx", ""];

/// What follows the fence and its tag: `\s*\n([\s\S]*?)```\s*$`.
fn match_fence_tail(after: &str) -> Option<&str> {
    // `\s*` is greedy but must leave one `\n` to match, so it backs off to the
    // last `\n` of the whitespace run. Earlier `\n`s only give a capture that
    // starts sooner, with the same chance of finding a closing fence.
    let run_len = after
        .char_indices()
        .find(|&(_, c)| !is_js_whitespace(c))
        .map_or(after.len(), |(i, _)| i);
    let newline = after[..run_len].rfind('\n')?;
    let body = &after[newline + 1..];

    // The capture is lazy: it ends at the first "```" that has only whitespace
    // after it. Overlapping fences ("````") are tried at every position.
    let mut from = 0;
    while let Some(found) = body[from..].find("```") {
        let at = from + found;
        if js_trim(&body[at + 3..]).is_empty() {
            return Some(&body[..at]);
        }
        from = at + body[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Strip markdown code fences that LLMs commonly wrap code in.
/// Handles ```js, ```javascript, ```typescript, ```ts, or bare ```.
fn strip_code_fences(code: &str) -> &str {
    // Rust port: the regex `/^```(?:js|javascript|typescript|ts|tsx|jsx)?\s*\n([\s\S]*?)```\s*$/`
    // is matched by hand, with its backtracking: the tags are tried in order,
    // and a tag that fails further on gives way to the next one.
    let Some(rest) = code.strip_prefix("```") else {
        return code;
    };
    for tag in FENCE_TAGS {
        if let Some(after) = rest.strip_prefix(tag)
            && let Some(captured) = match_fence_tail(after)
        {
            return captured;
        }
    }
    code
}

/// Where the last statement starts, and the text span of its expression.
// Rust port: acorn's `ast.body` holds directives such as "use strict" as
// ExpressionStatements. oxc keeps them in `program.directives`, so they are
// counted as statements that come first.
struct LastExpression {
    statement_start: usize,
    expression_start: usize,
    expression_end: usize,
}

/// The JavaScript's `try` block: `None` stands for a thrown error.
fn try_normalize(source: &str) -> Option<String> {
    let allocator = Allocator::new();
    // Rust port: acorn's `ecmaVersion: "latest", sourceType: "module"` is
    // `SourceType::mjs()`. `preserve_parens: false` matches acorn, whose nodes
    // exclude the surrounding parentheses. Regular expression literals are
    // parsed too, as acorn validates them.
    let options = ParseOptions {
        preserve_parens: false,
        parse_regular_expression: true,
        ..ParseOptions::default()
    };
    let parsed = Parser::new(&allocator, source, SourceType::mjs())
        .with_options(options)
        .parse();
    // acorn throws on any syntax error.
    if parsed.fatal_error || parsed.diagnostics.has_errors() {
        return None;
    }
    let program = &parsed.program;
    let statement_count = program.directives.len() + program.body.len();

    // Rust port: oxc spans are UTF-8 byte offsets into `source` where acorn's
    // are UTF-16 offsets, so slicing the `&str` with them gives the same text.
    // `get` keeps a bad span from panicking; it takes the catch branch.
    let slice = |start: u32, end: u32| source.get(start as usize..end as usize);

    if program.directives.is_empty() && program.body.len() == 1 {
        match &program.body[0] {
            // Already an arrow function — pass through
            Statement::ExpressionStatement(stmt) => {
                if let Expression::ArrowFunctionExpression(arrow) = &stmt.expression {
                    // Slice the node so trailing semicolons/comments don't leak into `(${code})()`
                    return slice(arrow.span.start, arrow.span.end).map(str::to_string);
                }
            }
            // export default <expression> → unwrap to just the expression
            Statement::ExportDefaultDeclaration(export) => {
                let decl_span = export.declaration.span();
                let inner = slice(decl_span.start, decl_span.end)?;

                // Anonymous function/class declarations aren't valid as standalone
                // statements — wrap them as expressions directly.
                match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(function)
                        if function.id.is_none() =>
                    {
                        return Some(format!("async () => {{\nreturn ({inner})();\n}}"));
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) if class.id.is_none() => {
                        return Some(format!("async () => {{\nreturn ({inner});\n}}"));
                    }
                    _ => {}
                }

                return Some(normalize_code(inner));
            }
            // Single named function declaration → wrap and call it
            Statement::FunctionDeclaration(function) => {
                let name = function.id.as_ref().map_or("fn", |id| id.name.as_str());
                return Some(format!("async () => {{\n{source}\nreturn {name}();\n}}"));
            }
            _ => {}
        }
    }

    // Last statement is expression → splice in return
    let last = match program.body.last() {
        Some(Statement::ExpressionStatement(stmt)) => {
            let span = stmt.expression.span();
            Some(LastExpression {
                statement_start: stmt.span.start as usize,
                expression_start: span.start as usize,
                expression_end: span.end as usize,
            })
        }
        Some(_) => None,
        None => program.directives.last().map(|directive| LastExpression {
            statement_start: directive.span.start as usize,
            expression_start: directive.expression.span.start as usize,
            expression_end: directive.expression.span.end as usize,
        }),
    };
    if statement_count > 0
        && let Some(last) = last
    {
        let before = source.get(..last.statement_start)?;
        let expr_text = source.get(last.expression_start..last.expression_end)?;
        return Some(format!("async () => {{\n{before}return ({expr_text})\n}}"));
    }

    Some(format!("async () => {{\n{source}\n}}"))
}

/// Turn the model's code into one async arrow function.
pub fn normalize_code(code: &str) -> String {
    let trimmed = strip_code_fences(js_trim(code));
    if js_trim(trimmed).is_empty() {
        return "async () => {}".to_string();
    }

    let source = js_trim(trimmed);

    try_normalize(source).unwrap_or_else(|| format!("async () => {{\n{source}\n}}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod normalize_code {
        use super::*;

        mod empty_whitespace_input {
            use super::*;

            #[test]
            fn returns_default_async_arrow_for_empty_string() {
                assert_eq!(normalize_code(""), "async () => {}");
            }

            #[test]
            fn returns_default_async_arrow_for_whitespace_only_string() {
                assert_eq!(normalize_code("   \n\t  "), "async () => {}");
            }
        }

        mod arrow_function_passthrough {
            use super::*;

            #[test]
            fn passes_through_a_simple_async_arrow_function() {
                let code = "async () => { return 1; }";
                assert_eq!(normalize_code(code), code);
            }

            #[test]
            fn passes_through_a_sync_arrow_function() {
                let code = "() => { return 1; }";
                assert_eq!(normalize_code(code), code);
            }

            #[test]
            fn passes_through_an_arrow_with_parameters() {
                let code = "async (a, b) => { return a + b; }";
                assert_eq!(normalize_code(code), code);
            }

            #[test]
            fn passes_through_a_concise_body_arrow_function() {
                let code = "() => 42";
                assert_eq!(normalize_code(code), code);
            }

            #[test]
            fn strips_a_trailing_semicolon_from_an_arrow() {
                assert_eq!(
                    normalize_code("async () => { return 1; };"),
                    "async () => { return 1; }"
                );
                assert_eq!(normalize_code("async () => 1;"), "async () => 1");
            }

            #[test]
            fn strips_a_trailing_line_comment_from_an_arrow() {
                let result = normalize_code("async () => 1 // done");
                assert_eq!(result, "async () => 1");
                // Rust port: the TypeScript checks that `new Function(...)` does
                // not throw. There is no `Function` here, so the same text is
                // parsed as a function body (top-level `return` allowed).
                let wrapped = format!("return ({result})();");
                let allocator = Allocator::new();
                let options = ParseOptions {
                    allow_return_outside_function: true,
                    ..ParseOptions::default()
                };
                let parsed = Parser::new(&allocator, &wrapped, SourceType::script())
                    .with_options(options)
                    .parse();
                assert!(!parsed.fatal_error && !parsed.diagnostics.has_errors());
            }
        }

        mod trailing_expression_return_insertion {
            use super::*;

            #[test]
            fn wraps_a_single_expression_and_returns_it() {
                let result = normalize_code("1 + 2");
                assert_eq!(result, "async () => {\nreturn (1 + 2)\n}");
            }

            #[test]
            fn keeps_preceding_statements_and_returns_the_last_expression() {
                let code = "const x = 10;\nx * 2";
                let result = normalize_code(code);
                assert!(result.contains("const x = 10;"));
                assert!(result.contains("return (x * 2)"));
                assert!(result.starts_with("async () => {"));
            }

            #[test]
            fn returns_a_function_call_expression() {
                let result = normalize_code("console.log(\"hello\")");
                assert!(result.contains("return (console.log(\"hello\"))"));
            }

            #[test]
            fn returns_an_await_expression() {
                let result = normalize_code("await fetch('http://example.com')");
                assert!(result.contains("return (await fetch('http://example.com'))"));
            }
        }

        mod non_expression_last_statement_plain_wrap {
            use super::*;

            #[test]
            fn wraps_a_variable_declaration() {
                let code = "const x = 42";
                let result = normalize_code(code);
                assert_eq!(result, "async () => {\nconst x = 42\n}");
            }

            #[test]
            fn wraps_a_for_loop() {
                let code = "for (let i = 0; i < 10; i++) {}";
                let result = normalize_code(code);
                assert_eq!(result, format!("async () => {{\n{code}\n}}"));
            }

            #[test]
            fn wraps_an_if_statement() {
                let code = "if (true) { doStuff(); }";
                let result = normalize_code(code);
                assert_eq!(result, format!("async () => {{\n{code}\n}}"));
            }

            #[test]
            fn wraps_multiple_statements_ending_with_a_declaration() {
                let code = "const a = 1;\nconst b = 2;";
                let result = normalize_code(code);
                assert_eq!(result, format!("async () => {{\n{code}\n}}"));
            }
        }

        mod parse_error_fallback {
            use super::*;

            #[test]
            fn wraps_syntactically_invalid_code_as_is() {
                let code = "const = oops {{{";
                let result = normalize_code(code);
                assert_eq!(result, format!("async () => {{\n{code}\n}}"));
            }
        }

        mod whitespace_trimming {
            use super::*;

            #[test]
            fn trims_leading_and_trailing_whitespace_before_processing() {
                let result = normalize_code("  () => 42  ");
                assert_eq!(result, "() => 42");
            }
        }

        // ── LLM failure modes ──────────────────────────────────────────────

        mod markdown_code_fences {
            use super::*;

            #[test]
            fn strips_js_fences() {
                let code = "```js\nasync () => { return 1; }\n```";
                assert_eq!(normalize_code(code), "async () => { return 1; }");
            }

            #[test]
            fn strips_javascript_fences() {
                let code = "```javascript\nconst x = 1;\nx + 2\n```";
                let result = normalize_code(code);
                assert!(result.contains("return (x + 2)"));
                assert!(!result.contains("```"));
            }

            #[test]
            fn strips_typescript_fences() {
                let code = "```typescript\n() => 42\n```";
                assert_eq!(normalize_code(code), "() => 42");
            }

            #[test]
            fn strips_ts_fences() {
                let code = "```ts\n() => 42\n```";
                assert_eq!(normalize_code(code), "() => 42");
            }

            #[test]
            fn strips_tsx_fences() {
                let code = "```tsx\n() => 42\n```";
                assert_eq!(normalize_code(code), "() => 42");
            }

            #[test]
            fn strips_jsx_fences() {
                let code = "```jsx\n() => 42\n```";
                assert_eq!(normalize_code(code), "() => 42");
            }

            #[test]
            fn strips_bare_fences_with_no_language_tag() {
                let code = "```\nasync () => { return 1; }\n```";
                assert_eq!(normalize_code(code), "async () => { return 1; }");
            }

            #[test]
            fn handles_fences_with_trailing_whitespace() {
                let code = "```js\nasync () => { return 1; }\n```  ";
                assert_eq!(normalize_code(code), "async () => { return 1; }");
            }

            #[test]
            fn does_not_strip_fences_if_code_is_not_fully_wrapped() {
                // Only one backtick fence, not a complete pair
                let code = "```js\nasync () => { return 1; }";
                let result = normalize_code(code);
                // Falls through to parse error → wrapped
                assert!(result.contains("async () => {"));
            }
        }

        mod export_default_unwrapping {
            use super::*;

            #[test]
            fn unwraps_export_default_arrow_function() {
                let code = "export default async () => { return 1; }";
                assert_eq!(normalize_code(code), "async () => { return 1; }");
            }

            #[test]
            fn unwraps_export_default_sync_arrow_function() {
                let code = "export default () => { return 1; }";
                assert_eq!(normalize_code(code), "() => { return 1; }");
            }

            #[test]
            fn unwraps_export_default_expression_and_normalizes_it() {
                let code = "export default 42";
                let result = normalize_code(code);
                assert!(result.contains("return (42)"));
            }

            #[test]
            fn wraps_anonymous_export_default_function_as_iife() {
                let code = "export default function() { return 42; }";
                let result = normalize_code(code);
                assert_eq!(
                    result,
                    "async () => {\nreturn (function() { return 42; })();\n}"
                );
            }

            #[test]
            fn wraps_anonymous_export_default_class_as_expression() {
                let code = "export default class { constructor() {} }";
                let result = normalize_code(code);
                assert_eq!(
                    result,
                    "async () => {\nreturn (class { constructor() {} });\n}"
                );
            }
        }

        mod named_function_declaration_auto_call {
            use super::*;

            #[test]
            fn wraps_and_calls_a_single_named_function() {
                let code = "async function doStuff() { return 42; }";
                let result = normalize_code(code);
                assert!(result.contains(code));
                assert!(result.contains("return doStuff();"));
                assert!(result.starts_with("async () => {"));
            }

            #[test]
            fn wraps_and_calls_a_sync_named_function() {
                let code = "function compute() { return 1 + 2; }";
                let result = normalize_code(code);
                assert!(result.contains(code));
                assert!(result.contains("return compute();"));
            }

            #[test]
            fn does_not_auto_call_when_there_are_multiple_statements() {
                // Multiple statements: function + a call → not a single FunctionDeclaration
                let code = "function helper() { return 1; }\nhelper()";
                let result = normalize_code(code);
                // Last statement is expression → return insertion
                assert!(result.contains("return (helper())"));
            }
        }

        mod iife_passthrough {
            use super::*;

            #[test]
            fn wraps_iife_with_return_technically_works() {
                let code = "(async () => { return 42; })()";
                let result = normalize_code(code);
                // Last expression → gets returned — this is functional
                assert!(result.contains("return ((async () => { return 42; })())"));
            }
        }

        mod top_level_return_parse_error_in_module_mode {
            use super::*;

            #[test]
            fn wraps_top_level_return_works_by_accident_in_catch_branch() {
                let code = "return 42";
                let result = normalize_code(code);
                // Parse error → caught → wrapped → actually works at runtime
                assert_eq!(result, "async () => {\nreturn 42\n}");
            }
        }

        mod combined_llm_quirks {
            use super::*;

            #[test]
            fn handles_code_fences_export_default_arrow() {
                let code = "```js\nexport default async () => { return 1; }\n```";
                assert_eq!(normalize_code(code), "async () => { return 1; }");
            }

            #[test]
            fn handles_code_fences_named_function() {
                let code = "```js\nasync function run() { return await codemode.searchWeb({ query: 'test' }); }\n```";
                let result = normalize_code(code);
                assert!(result.contains("return run();"));
                assert!(!result.contains("```"));
            }
        }
    }

    // Rust port: extra tests (not in normalize.test.ts)

    mod js_trim_set {
        use super::*;

        #[test]
        fn trims_the_byte_order_mark_but_not_next_line() {
            assert_eq!(js_trim("\u{feff} a \u{feff}"), "a");
            assert_eq!(js_trim("\u{85}a\u{85}"), "\u{85}a\u{85}");
            assert_eq!(js_trim("\u{a0}\u{2028}\u{3000}a\u{1680}"), "a");
            assert_eq!(normalize_code("\u{feff}() => 1\u{feff}"), "() => 1");
        }
    }

    mod fence_matching {
        use super::*;

        #[test]
        fn tsx_matches_after_ts_fails() {
            assert_eq!(strip_code_fences("```tsx\nx\n```"), "x\n");
        }

        #[test]
        fn javascript_matches_after_js_fails() {
            assert_eq!(strip_code_fences("```javascript\nx\n```"), "x\n");
        }

        #[test]
        fn unknown_tag_fails_the_whole_match() {
            let code = "```python\nx = 1\n```";
            assert_eq!(strip_code_fences(code), code);
        }

        #[test]
        fn blank_lines_after_the_fence_are_swallowed_but_one_newline_stays() {
            assert_eq!(strip_code_fences("```js  \n\n\n  x\n```"), "  x\n");
            assert_eq!(strip_code_fences("```js \t\n\nx\n```"), "x\n");
            // No newline at all: no match.
            assert_eq!(strip_code_fences("```js x```"), "```js x```");
            assert_eq!(strip_code_fences("```x\n```"), "```x\n```");
        }

        #[test]
        fn capture_ends_at_the_first_fence_followed_only_by_whitespace() {
            // The first "```" has text after it, so the capture goes on.
            assert_eq!(strip_code_fences("```\na ```b\n```"), "a ```b\n");
            // The first "```" is followed by another fence, so the capture goes on
            // to the last one.
            assert_eq!(strip_code_fences("```\na\n```\n```"), "a\n```\n");
            assert_eq!(strip_code_fences("```\na\n```\n"), "a\n");
            assert_eq!(strip_code_fences("```\na\n```\u{feff}"), "a\n");
        }

        #[test]
        fn overlapping_fences_are_found() {
            assert_eq!(strip_code_fences("```\na````"), "a`");
        }

        #[test]
        fn empty_capture_is_allowed() {
            assert_eq!(strip_code_fences("```\n```"), "");
            assert_eq!(normalize_code("```\n```"), "async () => {}");
        }

        #[test]
        fn unicode_before_the_closing_fence() {
            assert_eq!(strip_code_fences("```js\n😀\n```"), "😀\n");
        }
    }

    mod extras {
        use super::*;

        #[test]
        fn parentheses_are_not_doubled() {
            assert_eq!(
                normalize_code("(1 + 2)"),
                "async () => {\nreturn (1 + 2)\n}"
            );
            assert_eq!(normalize_code("(() => 42)"), "() => 42");
        }

        #[test]
        fn a_lone_directive_is_returned() {
            assert_eq!(
                normalize_code("\"hello\""),
                "async () => {\nreturn (\"hello\")\n}"
            );
        }

        #[test]
        fn directives_count_as_statements() {
            // Two statements, so no single-statement branch applies.
            assert_eq!(
                normalize_code("\"a\"; foo()"),
                "async () => {\n\"a\"; return (foo())\n}"
            );
            assert_eq!(
                normalize_code("\"use strict\";\nconst x = 1;"),
                "async () => {\n\"use strict\";\nconst x = 1;\n}"
            );
        }

        #[test]
        fn unicode_before_the_last_expression_slices_correctly() {
            let result = normalize_code("const s = \"héllo 😀\";\ns + \"é😀\"");
            assert_eq!(
                result,
                "async () => {\nconst s = \"héllo 😀\";\nreturn (s + \"é😀\")\n}"
            );
        }

        #[test]
        fn an_empty_body_is_wrapped() {
            assert_eq!(
                normalize_code("// only a comment"),
                "async () => {\n// only a comment\n}"
            );
            assert_eq!(normalize_code(";"), "async () => {\n;\n}");
        }

        #[test]
        fn anonymous_default_function_expression_in_parentheses() {
            // The declaration's span excludes the parentheses, as acorn's does,
            // so the recursion sees a bare `function() {...}`, a syntax error.
            assert_eq!(
                normalize_code("export default (function() { return 1; })"),
                "async () => {\nfunction() { return 1; }\n}"
            );
        }

        #[test]
        fn named_default_function_is_auto_called() {
            let result = normalize_code("export default function go() { return 1; }");
            assert_eq!(
                result,
                "async () => {\nfunction go() { return 1; }\nreturn go();\n}"
            );
        }
    }
}
