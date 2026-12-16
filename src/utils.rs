//! Port of packages/codemode/src/utils.ts (codemode 0.5.9, 4d40001).
//!
//! Helpers for turning tool names into JavaScript identifiers and for
//! escaping strings in generated TypeScript.

// Rust port: the JavaScript `Set` is a slice, searched with `contains`.
const JS_RESERVED: &[&str] = &[
    "abstract",
    "arguments",
    "await",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "double",
    "else",
    "enum",
    "eval",
    "export",
    "extends",
    "false",
    "final",
    "finally",
    "float",
    "for",
    "function",
    "goto",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "int",
    "interface",
    "let",
    "long",
    "native",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "static",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "true",
    "try",
    "typeof",
    "undefined",
    "var",
    "void",
    "volatile",
    "while",
    "with",
    "yield",
];

/// JavaScript's regex `\s`: WhiteSpace plus LineTerminator. This is not
/// Rust's `char::is_whitespace` (which includes U+0085 and omits U+FEFF).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000b}' | '\u{000c}' | '\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Sanitize a tool name into a valid JavaScript identifier.
/// Replaces hyphens, dots, and spaces with `_`, strips other invalid chars,
/// prefixes digit-leading names with `_`, and appends `_` to JS reserved words.
pub fn sanitize_tool_name(name: &str) -> String {
    if name.is_empty() {
        return "_".to_string();
    }

    // Replace common separators with underscores
    // (`name.replace(/[-.\s]/g, "_")`)
    let replaced: String = name
        .chars()
        .map(|c| {
            if c == '-' || c == '.' || is_js_whitespace(c) {
                '_'
            } else {
                c
            }
        })
        .collect();

    // Strip any remaining non-identifier characters
    // (`/[^a-zA-Z0-9_$]/g`)
    let mut sanitized: String = replaced
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .collect();

    if sanitized.is_empty() {
        return "_".to_string();
    }

    // Prefix with _ if starts with a digit
    if sanitized.starts_with(|c: char| c.is_ascii_digit()) {
        sanitized = format!("_{sanitized}");
    }

    // Append _ to reserved words
    if JS_RESERVED.contains(&sanitized.as_str()) {
        sanitized.push('_');
    }

    sanitized
}

/// Upper-case each `_x` (x in a-z) and the first character if it is a-z.
pub fn to_pascal_case(s: &str) -> String {
    // `.replace(/_([a-z])/g, (_, letter) => letter.toUpperCase())`:
    // matches are found left to right and do not overlap.
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_'
            && let Some(&next) = chars.peek()
            && next.is_ascii_lowercase()
        {
            out.push(next.to_ascii_uppercase());
            chars.next();
            continue;
        }
        out.push(c);
    }

    // `.replace(/^[a-z]/, (letter) => letter.toUpperCase())`
    match out.chars().next() {
        Some(first) if first.is_ascii_lowercase() => {
            let mut result = String::with_capacity(out.len());
            result.push(first.to_ascii_uppercase());
            result.push_str(&out[1..]);
            result
        }
        _ => out,
    }
}

/// Escape a character as a unicode escape sequence if it is a control character.
fn escape_control_char(ch: char) -> String {
    // Rust port: JavaScript reads `ch.charCodeAt(0)`, a UTF-16 unit. For a
    // character outside the BMP that is a surrogate (>= 0xd800), never a
    // control character, so the code point gives the same answer.
    let code = ch as u32;
    if code <= 0x1f || code == 0x7f {
        return format!("\\u{code:04x}");
    }
    ch.to_string()
}

/// Quote a property name if needed.
/// Escapes backslashes, quotes, and control characters.
pub fn quote_prop(name: &str) -> String {
    // `/^[a-zA-Z_$][a-zA-Z0-9_$]*$/`
    let mut chars = name.chars();
    let is_identifier = match chars.next() {
        Some(first) => {
            (first.is_ascii_alphabetic() || first == '_' || first == '$')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        }
        None => false,
    };
    if !is_identifier {
        let mut escaped = String::new();
        for ch in name.chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '\t' => escaped.push_str("\\t"),
                '\u{2028}' => escaped.push_str("\\u2028"),
                '\u{2029}' => escaped.push_str("\\u2029"),
                _ => escaped.push_str(&escape_control_char(ch)),
            }
        }
        return format!("\"{escaped}\"");
    }
    name.to_string()
}

/// Escape a string for use inside a double-quoted TypeScript string literal.
pub fn escape_string_literal(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push_str(&escape_control_char(ch)),
        }
    }
    out
}

/// Escape a string for use inside a JSDoc comment.
/// Prevents premature comment closure from star-slash sequences.
pub fn escape_js_doc(text: &str) -> String {
    text.replace("*/", "*\\/")
}

#[cfg(test)]
mod tests {
    use super::*;

    mod sanitize_tool_name {
        use super::super::sanitize_tool_name;

        #[test]
        fn should_replace_hyphens_with_underscores() {
            assert_eq!(sanitize_tool_name("get-weather"), "get_weather");
        }

        #[test]
        fn should_replace_dots_with_underscores() {
            assert_eq!(sanitize_tool_name("api.v2.search"), "api_v2_search");
        }

        #[test]
        fn should_replace_spaces_with_underscores() {
            assert_eq!(sanitize_tool_name("my tool"), "my_tool");
        }

        #[test]
        fn should_prefix_digit_leading_names_with_underscore() {
            assert_eq!(sanitize_tool_name("3drender"), "_3drender");
        }

        #[test]
        fn should_append_underscore_to_reserved_words() {
            assert_eq!(sanitize_tool_name("class"), "class_");
            assert_eq!(sanitize_tool_name("return"), "return_");
            assert_eq!(sanitize_tool_name("delete"), "delete_");
        }

        #[test]
        fn should_strip_special_characters() {
            assert_eq!(sanitize_tool_name("hello@world!"), "helloworld");
        }

        #[test]
        fn should_handle_empty_string() {
            assert_eq!(sanitize_tool_name(""), "_");
        }

        #[test]
        fn should_handle_string_with_only_special_characters() {
            // $ is a valid identifier character, so "@#$" → "$"
            assert_eq!(sanitize_tool_name("@#$"), "$");
            assert_eq!(sanitize_tool_name("@#!"), "_");
        }

        #[test]
        fn should_leave_valid_identifiers_unchanged() {
            assert_eq!(sanitize_tool_name("getWeather"), "getWeather");
            assert_eq!(sanitize_tool_name("_private"), "_private");
            assert_eq!(sanitize_tool_name("$jquery"), "$jquery");
        }
    }

    // Rust port: extra tests (not in utils.test.ts)

    #[test]
    fn sanitize_uses_javascript_whitespace() {
        // JS `\s` includes U+00A0, U+FEFF and U+3000, so these become `_`.
        assert_eq!(sanitize_tool_name("a\u{a0}b\u{feff}c\u{3000}d"), "a_b_c_d");
        // U+0085 is not JS `\s` (though Rust's is_whitespace says it is),
        // so it is stripped instead.
        assert_eq!(sanitize_tool_name("a\u{85}b"), "ab");
        // A name that is only a separator becomes "_" via the replacement.
        assert_eq!(sanitize_tool_name("-"), "_");
        // Astral characters are stripped.
        assert_eq!(sanitize_tool_name("a😀b"), "ab");
        // Reserved check happens after the digit prefix; "_1" is not reserved.
        assert_eq!(sanitize_tool_name("1"), "_1");
        assert_eq!(sanitize_tool_name("with-"), "with_");
    }

    #[test]
    fn to_pascal_case_basics() {
        assert_eq!(to_pascal_case(""), "");
        assert_eq!(to_pascal_case("get_weather"), "GetWeather");
        assert_eq!(to_pascal_case("getWeather"), "GetWeather");
        assert_eq!(to_pascal_case("Already"), "Already");
        assert_eq!(to_pascal_case("a_b_c"), "ABC");
    }

    #[test]
    fn to_pascal_case_only_touches_ascii_lowercase() {
        // `_` followed by a digit, an uppercase letter or non-ASCII stays.
        assert_eq!(to_pascal_case("a_1"), "A_1");
        assert_eq!(to_pascal_case("a_B"), "A_B");
        assert_eq!(to_pascal_case("a_é"), "A_é");
        assert_eq!(to_pascal_case("é_a"), "éA");
        // Trailing underscore has nothing to capture.
        assert_eq!(to_pascal_case("a_"), "A_");
    }

    #[test]
    fn to_pascal_case_matches_do_not_overlap() {
        // "a__b": the first `_` is followed by `_` (no match); the second
        // `_` matches `_b` -> "B". Result "a_B", then the first letter.
        assert_eq!(to_pascal_case("a__b"), "A_B");
        // "_a_b": `_a` -> "A", then `_b` -> "B": "AB". No second ^ change.
        assert_eq!(to_pascal_case("_a_b"), "AB");
    }

    #[test]
    fn quote_prop_leaves_identifiers_alone() {
        assert_eq!(quote_prop("foo"), "foo");
        assert_eq!(quote_prop("_a1"), "_a1");
        assert_eq!(quote_prop("$x"), "$x");
    }

    #[test]
    fn quote_prop_quotes_non_identifiers() {
        // The empty string fails `^[a-zA-Z_$][a-zA-Z0-9_$]*$`.
        assert_eq!(quote_prop(""), "\"\"");
        assert_eq!(quote_prop("1a"), "\"1a\"");
        assert_eq!(quote_prop("a-b"), "\"a-b\"");
        // Non-ASCII letters are not identifiers for this regex.
        assert_eq!(quote_prop("é"), "\"é\"");
    }

    #[test]
    fn quote_prop_escapes_special_characters() {
        assert_eq!(quote_prop("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_prop("a\\b"), "\"a\\\\b\"");
        assert_eq!(quote_prop("a\nb\rc\td"), "\"a\\nb\\rc\\td\"");
        // Other control chars: \u plus 4 lowercase hex digits.
        assert_eq!(quote_prop("a\u{1}b"), "\"a\\u0001b\"");
        assert_eq!(quote_prop("a\u{1f}b"), "\"a\\u001fb\"");
        assert_eq!(quote_prop("a\u{7f}b"), "\"a\\u007fb\"");
        // U+0080 is not escaped (code > 0x7f is left as is).
        assert_eq!(quote_prop("a\u{80}b"), "\"a\u{80}b\"");
        // U+2028 / U+2029 get explicit escapes.
        assert_eq!(quote_prop("a\u{2028}b\u{2029}c"), "\"a\\u2028b\\u2029c\"");
        // An astral character: `for...of` yields it whole, and its first
        // UTF-16 unit is a surrogate, not a control char, so it is kept.
        assert_eq!(quote_prop("a😀"), "\"a😀\"");
    }

    #[test]
    fn escape_string_literal_escapes_like_quote_prop() {
        assert_eq!(escape_string_literal(""), "");
        assert_eq!(escape_string_literal("plain"), "plain");
        // No surrounding quotes, and no identifier shortcut.
        assert_eq!(escape_string_literal("say \"hi\"\\"), "say \\\"hi\\\"\\\\");
        assert_eq!(escape_string_literal("a\nb\rc\td"), "a\\nb\\rc\\td");
        assert_eq!(
            escape_string_literal("\u{0}\u{1f}\u{7f}"),
            "\\u0000\\u001f\\u007f"
        );
        assert_eq!(escape_string_literal("\u{2028}\u{2029}"), "\\u2028\\u2029");
        assert_eq!(escape_string_literal("😀é"), "😀é");
    }

    #[test]
    fn escape_js_doc_escapes_comment_terminators() {
        assert_eq!(escape_js_doc("a */ b"), "a *\\/ b");
        assert_eq!(escape_js_doc("*/*/"), "*\\/*\\/");
        // "**/" -> the match is the last `*` plus `/`.
        assert_eq!(escape_js_doc("**/"), "**\\/");
        // "/*" and a lone "*" or "/" are untouched.
        assert_eq!(escape_js_doc("/* * /"), "/* * /");
        assert_eq!(escape_js_doc(""), "");
    }
}
