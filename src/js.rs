//! JavaScript semantics the port relies on.
//!
//! This module is not a port of a Code Mode file. It holds the JavaScript
//! behaviour that several ported modules must reproduce exactly: the
//! whitespace set, number printing and `JSON.stringify`. Each function names
//! the JavaScript it mirrors.

use serde_json::Value;

/// JavaScript's whitespace set: what `String.prototype.trim` removes and what
/// regex `\s` matches (WhiteSpace plus LineTerminator).
// Rust port: this is not `char::is_whitespace`, which also takes U+0085 and
// leaves out U+FEFF.
pub fn is_js_whitespace(c: char) -> bool {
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
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// ECMAScript `Number::toString(x)`: what `String(x)` and template literals
/// print for a number.
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x == 0.0 {
        // +0 and -0 both print "0".
        return "0".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-Infinity" } else { "Infinity" }.to_string();
    }
    if x < 0.0 {
        return format!("-{}", number_to_string(-x));
    }

    // Shortest round-trip digits: `{:e}` gives "d.ddde<exp>". With the digits
    // s (k of them) and x = s * 10^(n - k), n is exp + 1.
    let formatted = format!("{x:e}");
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let k = digits.len() as i32;
    let n = exponent + 1;

    if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let (int_part, frac_part) = digits.split_at(n as usize);
        format!("{int_part}.{frac_part}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let sign = if n - 1 < 0 { '-' } else { '+' };
        let exp = (n - 1).abs();
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{sign}{exp}")
        } else {
            format!("{first}.{rest}e{sign}{exp}")
        }
    }
}

/// `JSON.stringify` string quoting: `"`, `\`, and control characters below
/// U+0020 are escaped; everything else is written as is.
fn quote_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A JSON number the way JavaScript holds and prints it: as an f64.
fn json_number(n: &serde_json::Number) -> String {
    // Rust port: a u64/i64 is converted to f64 first, as JavaScript would
    // hold it. serde_json holds no NaN or infinity, so `None` is unreachable
    // here; it prints `null`, as `JSON.stringify(NaN)` does.
    match n.as_f64() {
        Some(f) if f.is_finite() => number_to_string(f),
        _ => "null".to_string(),
    }
}

/// `JSON.stringify(value)`: compact output.
// Rust port: object keys are written in the map's order; JavaScript lists
// integer-like keys first.
pub fn json_stringify(value: &Value) -> String {
    let mut out = String::new();
    write_compact(value, &mut out);
    out
}

fn write_compact(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&json_number(n)),
        Value::String(s) => quote_json_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                quote_json_string(key, out);
                out.push(':');
                write_compact(item, out);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(value, null, 2)`: two-space indent.
pub fn json_stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_pretty(value, 0, &mut out);
    out
}

fn push_indent(depth: usize, out: &mut String) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_pretty(value: &Value, depth: usize, out: &mut String) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(depth + 1, out);
                write_pretty(item, depth + 1, out);
            }
            out.push('\n');
            push_indent(depth, out);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push_str("{\n");
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(depth + 1, out);
                quote_json_string(key, out);
                out.push_str(": ");
                write_pretty(item, depth + 1, out);
            }
            out.push('\n');
            push_indent(depth, out);
            out.push('}');
        }
        // Scalars and empty containers print as in the compact form.
        other => write_compact(other, out),
    }
}

/// `n.toLocaleString()` for an integer, in the en-US locale: digits grouped
/// in threes with commas, and a leading `-` for a negative number.
// Rust port: only integers are needed (the callers format counts), so this
// takes an `i64` instead of a JavaScript number.
pub fn to_locale_string(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `haystack.replace(pattern, replacement)` for a string pattern and a string
/// replacement: only the first match is replaced, and the replacement follows
/// `GetSubstitution`. `$$` is `$`, `$&` is the match, `` $` `` is the text
/// before it and `$'` the text after it. Every other `$` stays literal: with a
/// string pattern there are no captures, so `$1` and `$<` are plain text.
// Rust port: a `&str` is already well-formed, and the slices fall on char
// boundaries because the match is found with `str::find`.
pub fn replace_first(haystack: &str, pattern: &str, replacement: &str) -> String {
    let Some(position) = haystack.find(pattern) else {
        return haystack.to_string();
    };
    let before = &haystack[..position];
    let after = &haystack[position + pattern.len()..];
    let mut out = String::from(before);
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                out.push('$');
                chars.next();
            }
            Some('&') => {
                out.push_str(pattern);
                chars.next();
            }
            Some('`') => {
                out.push_str(before);
                chars.next();
            }
            Some('\'') => {
                out.push_str(after);
                chars.next();
            }
            _ => out.push('$'),
        }
    }
    out.push_str(after);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    mod whitespace {
        use super::*;

        #[test]
        fn is_js_whitespace_matches_the_javascript_set() {
            for c in [
                '\t', '\n', '\u{b}', '\u{c}', '\r', ' ', '\u{a0}', '\u{1680}', '\u{2000}',
                '\u{200a}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}', '\u{feff}',
            ] {
                assert!(is_js_whitespace(c), "{:?}", c);
            }
            for c in ['\u{85}', '\u{200b}', '\u{180e}', 'a', '\u{0}', '\u{2fff}'] {
                assert!(!is_js_whitespace(c), "{:?}", c);
            }
        }

        #[test]
        fn js_trim_trims_both_ends_with_the_javascript_set() {
            assert_eq!(js_trim("\u{feff} a b \u{3000}"), "a b");
            assert_eq!(js_trim("\u{85}a\u{85}"), "\u{85}a\u{85}");
            assert_eq!(js_trim("  \n\t "), "");
            assert_eq!(js_trim(""), "");
        }
    }

    mod number_to_string {
        use super::*;

        #[test]
        fn special_values() {
            assert_eq!(number_to_string(f64::NAN), "NaN");
            assert_eq!(number_to_string(f64::INFINITY), "Infinity");
            assert_eq!(number_to_string(f64::NEG_INFINITY), "-Infinity");
            assert_eq!(number_to_string(0.0), "0");
            assert_eq!(number_to_string(-0.0), "0");
        }

        #[test]
        fn integers_and_fractions() {
            assert_eq!(number_to_string(1.0), "1");
            assert_eq!(number_to_string(-1.0), "-1");
            assert_eq!(number_to_string(1.5), "1.5");
            assert_eq!(number_to_string(0.1), "0.1");
            assert_eq!(number_to_string(1.0 / 3.0), "0.3333333333333333");
            assert_eq!(number_to_string(100.0), "100");
            assert_eq!(number_to_string(-1.5), "-1.5");
        }

        #[test]
        fn large_values() {
            assert_eq!(
                number_to_string(123456789012345680000.0),
                "123456789012345680000"
            );
            assert_eq!(number_to_string(9007199254740992.0), "9007199254740992");
            assert_eq!(number_to_string(9007199254740994.0), "9007199254740994");
            assert_eq!(number_to_string(1e21), "1e+21");
            assert_eq!(number_to_string(1.5e21), "1.5e+21");
            assert_eq!(number_to_string(f64::MAX), "1.7976931348623157e+308");
        }

        #[test]
        fn small_values() {
            assert_eq!(number_to_string(1e-6), "0.000001");
            assert_eq!(number_to_string(1e-7), "1e-7");
            assert_eq!(number_to_string(1.5e-7), "1.5e-7");
            assert_eq!(number_to_string(5e-324), "5e-324");
            assert_eq!(number_to_string(-1e-7), "-1e-7");
        }
    }

    mod json_stringify {
        use super::*;

        #[test]
        fn scalars() {
            assert_eq!(json_stringify(&json!(null)), "null");
            assert_eq!(json_stringify(&json!(true)), "true");
            assert_eq!(json_stringify(&json!("a")), "\"a\"");
            assert_eq!(json_stringify(&json!(1.0)), "1");
            assert_eq!(json_stringify(&json!(1e21)), "1e+21");
            assert_eq!(json_stringify(&json!(-2.5)), "-2.5");
            assert_eq!(json_stringify(&json!(u64::MAX)), "18446744073709552000");
            assert_eq!(json_stringify(&json!(42)), "42");
        }

        #[test]
        fn nested_values_keep_key_order() {
            let value = json!({"b": [1, {"z": null, "a": [] }], "a": {}, "c": "x"});
            assert_eq!(
                json_stringify(&value),
                r#"{"b":[1,{"z":null,"a":[]}],"a":{},"c":"x"}"#
            );
        }

        #[test]
        fn escapes_strings_and_keys() {
            assert_eq!(
                json_stringify(&json!("\"\\\u{8}\u{c}\n\r\t")),
                r#""\"\\\b\f\n\r\t""#
            );
            assert_eq!(
                json_stringify(&json!("\u{0}\u{1f}\u{b}")),
                r#""\u0000\u001f\u000b""#
            );
            assert_eq!(json_stringify(&json!({"a\"\n": 1})), r#"{"a\"\n":1}"#);
        }

        #[test]
        fn leaves_other_characters_as_is() {
            let s = "\u{7f}\u{2028}\u{2029}é😀";
            assert_eq!(json_stringify(&json!(s)), format!("\"{s}\""));
        }
    }

    mod json_stringify_pretty {
        use super::*;

        #[test]
        fn nested_object_and_array() {
            let value = json!({"a": 1, "b": [true, {"c": "x"}], "d": {"e": null}});
            assert_eq!(
                json_stringify_pretty(&value),
                "{\n  \"a\": 1,\n  \"b\": [\n    true,\n    {\n      \"c\": \"x\"\n    }\n  ],\n  \"d\": {\n    \"e\": null\n  }\n}"
            );
        }

        #[test]
        fn empty_containers() {
            assert_eq!(json_stringify_pretty(&json!([])), "[]");
            assert_eq!(json_stringify_pretty(&json!({})), "{}");
            assert_eq!(
                json_stringify_pretty(&json!({"a": [], "b": {}})),
                "{\n  \"a\": [],\n  \"b\": {}\n}"
            );
        }

        #[test]
        fn scalars_and_numbers() {
            assert_eq!(json_stringify_pretty(&json!(1.0)), "1");
            assert_eq!(json_stringify_pretty(&json!("a\nb")), "\"a\\nb\"");
            assert_eq!(json_stringify_pretty(&json!([1, 2])), "[\n  1,\n  2\n]");
        }
    }

    mod to_locale_string {
        use super::*;

        #[test]
        fn groups_digits_in_threes() {
            assert_eq!(to_locale_string(1234567), "1,234,567");
            assert_eq!(to_locale_string(1000), "1,000");
            assert_eq!(to_locale_string(100000), "100,000");
            assert_eq!(to_locale_string(70000), "70,000");
        }

        #[test]
        fn leaves_short_numbers_alone() {
            assert_eq!(to_locale_string(999), "999");
            assert_eq!(to_locale_string(0), "0");
            assert_eq!(to_locale_string(7), "7");
        }

        #[test]
        fn keeps_the_sign() {
            assert_eq!(to_locale_string(-1234), "-1,234");
            assert_eq!(to_locale_string(-12), "-12");
            assert_eq!(to_locale_string(i64::MIN), "-9,223,372,036,854,775,808");
        }
    }

    // Checked against Node: `"...".replace(pattern, replacement)`.
    mod replace_first {
        use super::*;

        #[test]
        fn dollar_dollar_is_a_dollar() {
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$$"), "a$b");
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$$$"), "a$$b");
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$$1"), "a$1b");
        }

        #[test]
        fn dollar_ampersand_is_the_match() {
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$&"), "a{{t}}b");
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$&$&"), "a{{t}}{{t}}b");
        }

        #[test]
        fn backtick_and_quote_are_the_text_around_the_match() {
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$`"), "aab");
            assert_eq!(replace_first("a{{t}}b", "{{t}}", "$'"), "abb");
            assert_eq!(replace_first("é{{t}}😀", "{{t}}", "[$`|$']"), "é[é|😀]😀");
        }

        #[test]
        fn other_dollars_stay_literal() {
            assert_eq!(
                replace_first("a{{t}}b", "{{t}}", "$1 $0 $< $x $"),
                "a$1 $0 $< $x $b"
            );
        }

        #[test]
        fn only_the_first_match_is_replaced() {
            assert_eq!(
                replace_first("a{{t}}b{{t}}", "{{t}}", "x$$$$y"),
                "ax$$yb{{t}}"
            );
        }

        #[test]
        fn no_match_returns_the_haystack() {
            assert_eq!(replace_first("ab", "{{t}}", "z"), "ab");
        }
    }
}
