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

/// One collation element: a primary weight, then secondary (accent) and
/// tertiary (case) weights, compared in that order of levels.
#[derive(Clone, Copy)]
struct CollationElement {
    primary: u32,
    secondary: u8,
    tertiary: u8,
}

// Punctuation in ICU's root order for printable ASCII, after the whitespace
// controls (tab to carriage return) and the space.
const LOCALE_PUNCTUATION: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

// Primary weight bands: whitespace and ASCII punctuation, then other
// non-ASCII symbols, then digits, then letters (10 apart, so a letter like
// `ð` can sit between `d` and `e`), then other scripts.
const SYMBOL_BAND: u32 = 1_000;
const DIGIT_BAND: u32 = 2_000_000;
const LETTER_BAND: u32 = 3_000_000;
const OTHER_BAND: u32 = 4_000_000;

fn letter_primary(letter: char) -> u32 {
    LETTER_BAND + (letter as u32 - 'a' as u32) * 10
}

// The collation elements of one character; nothing for a control character
// ICU ignores.
fn push_collation_elements(c: char, out: &mut Vec<CollationElement>) {
    let element = |primary, secondary, tertiary| CollationElement {
        primary,
        secondary,
        tertiary,
    };
    match c {
        '\t'..='\r' => out.push(element(c as u32 - 8, 0, 0)),
        ' ' => out.push(element(6, 0, 0)),
        '0'..='9' => out.push(element(DIGIT_BAND + (c as u32 - '0' as u32), 0, 0)),
        'a'..='z' => out.push(element(letter_primary(c), 0, 0)),
        'A'..='Z' => out.push(element(letter_primary(c.to_ascii_lowercase()), 0, 1)),
        c if c.is_ascii() => {
            if let Some(index) = LOCALE_PUNCTUATION.find(c) {
                out.push(element(7 + index as u32, 0, 0));
            }
            // Other ASCII controls are completely ignorable.
        }
        // Latin-1 letters. Upper case is the lower-case letter 0x20 below.
        '\u{c0}'..='\u{de}' if c != '\u{d7}' => {
            let mut lower = Vec::new();
            let Some(l) = char::from_u32(c as u32 + 0x20) else {
                return;
            };
            push_collation_elements(l, &mut lower);
            for mut e in lower {
                e.tertiary += 1;
                out.push(e);
            }
        }
        '\u{df}' => {
            // ß sorts as "ss", after it.
            out.push(element(letter_primary('s'), 0, 2));
            out.push(element(letter_primary('s'), 0, 2));
        }
        '\u{e6}' => {
            // æ sorts as "ae", after it and after any accented form of it.
            out.push(element(letter_primary('a'), 9, 0));
            out.push(element(letter_primary('e'), 9, 0));
        }
        // ð is a variant of d: same primary, a larger secondary weight.
        '\u{f0}' => out.push(element(letter_primary('d'), 8, 0)),
        '\u{fe}' => out.push(element(letter_primary('z') + 5, 0, 0)),
        '\u{e0}'..='\u{ff}' if c != '\u{f7}' => {
            let (base, accent) = match c {
                '\u{e1}' => ('a', 1),
                '\u{e0}' => ('a', 2),
                '\u{e2}' => ('a', 3),
                '\u{e5}' => ('a', 4),
                '\u{e4}' => ('a', 5),
                '\u{e3}' => ('a', 6),
                '\u{e7}' => ('c', 7),
                '\u{e9}' => ('e', 1),
                '\u{e8}' => ('e', 2),
                '\u{ea}' => ('e', 3),
                '\u{eb}' => ('e', 5),
                '\u{ed}' => ('i', 1),
                '\u{ec}' => ('i', 2),
                '\u{ee}' => ('i', 3),
                '\u{ef}' => ('i', 5),
                '\u{f1}' => ('n', 6),
                '\u{f3}' => ('o', 1),
                '\u{f2}' => ('o', 2),
                '\u{f4}' => ('o', 3),
                '\u{f6}' => ('o', 5),
                '\u{f5}' => ('o', 6),
                '\u{f8}' => ('o', 7),
                '\u{fa}' => ('u', 1),
                '\u{f9}' => ('u', 2),
                '\u{fb}' => ('u', 3),
                '\u{fc}' => ('u', 5),
                '\u{fd}' => ('y', 1),
                _ => ('y', 5),
            };
            out.push(element(letter_primary(base), accent, 0));
        }
        c if c.is_alphabetic() => out.push(element(OTHER_BAND + c as u32, 0, 0)),
        c if (c as u32) < 0xa0 => {} // C1 controls: ignorable
        c => out.push(element(SYMBOL_BAND + c as u32, 0, 0)),
    }
}

/// `a.localeCompare(b)` with no locale or options, as an `Ordering`.
// Rust port: `localeCompare` is ICU collation in the host's locale (checked
// against Node 26 with ICU 79.1; `en-US` and the default agree). This is a
// small stand-in for it: exact for printable ASCII, and for the Latin-1
// letters (accents, `æ ß ð þ ø`) it has been checked on; approximate beyond
// that (other scripts and symbols sort by code point, after the letters and
// before the digits respectively, and combining marks are not handled).
// Comparison runs level by level: primary (punctuation, then digits, then
// letters, case-folded), then secondary (accents), then tertiary (lower case
// before upper case). At each level it goes left to right and a shorter
// prefix sorts first. ASCII controls other than tab to carriage return are
// ignorable, as in ICU.
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let elements = |s: &str| {
        let mut out = Vec::new();
        for c in s.chars() {
            push_collation_elements(c, &mut out);
        }
        out
    };
    let (a, b) = (elements(a), elements(b));
    let level = |key: fn(&CollationElement) -> u32| a.iter().map(key).cmp(b.iter().map(key));
    level(|e| e.primary)
        .then_with(|| level(|e| e.secondary as u32))
        .then_with(|| level(|e| e.tertiary as u32))
}

/// `encodeURIComponent(s)`: percent-encodes the UTF-8 bytes of every character
/// except `A-Z a-z 0-9 - _ . ! ~ * ' ( )`, with upper-case hex.
// Rust port: a `&str` holds no lone surrogates, so there is no `URIError` case.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `s.length`: the length of a string in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(0, max_units)`: the longest prefix within `max_units` UTF-16 code
/// units.
// Rust port: a Rust string can't hold half a surrogate pair, so whole
// characters are kept while their UTF-16 length stays within `max_units`; a
// pair that straddles the cut is dropped, where JavaScript would keep its
// first half.
pub fn utf16_prefix(s: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (index, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max_units {
            return &s[..index];
        }
    }
    s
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
            // Without the `preserve-order` feature the map is sorted by key.
            let expected = if cfg!(feature = "preserve-order") {
                r#"{"b":[1,{"z":null,"a":[]}],"a":{},"c":"x"}"#
            } else {
                r#"{"a":{},"b":[1,{"a":[],"z":null}],"c":"x"}"#
            };
            assert_eq!(json_stringify(&value), expected);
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

    mod locale_compare {
        use super::*;
        use std::cmp::Ordering;

        fn sorted(items: &[&str]) -> Vec<String> {
            let mut v: Vec<String> = items.iter().map(|s| s.to_string()).collect();
            v.sort_by(|a, b| locale_compare(a, b));
            v
        }

        // Expected orders below come from Node 26 (ICU 79.1): `localeCompare`
        // with no arguments, which agrees with `"en-US"` on all of them.

        #[test]
        fn printable_ascii_characters_sort_in_icu_order() {
            let all: String = (32u8..127).rev().map(char::from).collect();
            let mut chars: Vec<char> = all.chars().collect();
            chars.sort_by(|a, b| locale_compare(&a.to_string(), &b.to_string()));
            let got: String = chars.into_iter().collect();
            assert_eq!(
                got,
                " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ"
            );
        }

        #[test]
        fn the_mixed_list_sorts_as_node_does() {
            let got = sorted(&[
                "a.B", "a.b", "A.b", "a_b", "a.c", "a-b", "a1", "a10", "a2", "Zed", "apple", "_x",
                "é", "e", "f", "résumé", "resume", "a b", "a.b2", "a.B2",
            ]);
            assert_eq!(
                got,
                [
                    "_x", "a b", "a_b", "a-b", "a.b", "a.B", "A.b", "a.b2", "a.B2", "a.c", "a1",
                    "a10", "a2", "apple", "e", "é", "f", "resume", "résumé", "Zed"
                ]
            );
        }

        #[test]
        fn case_is_only_a_final_tie_break() {
            assert_eq!(locale_compare("apple", "Zed"), Ordering::Less);
            assert_eq!(locale_compare("a", "A"), Ordering::Less);
            assert_eq!(locale_compare("Ab", "aC"), Ordering::Less);
            assert_eq!(locale_compare("same", "same"), Ordering::Equal);
        }

        #[test]
        fn a_shorter_prefix_sorts_first_and_digits_are_not_numbers() {
            assert_eq!(locale_compare("a", "ab"), Ordering::Less);
            assert_eq!(locale_compare("", "a"), Ordering::Less);
            assert_eq!(sorted(&["a2", "a10", "a1"]), ["a1", "a10", "a2"]);
        }

        #[test]
        fn whitespace_controls_count_and_other_controls_are_ignored() {
            assert_eq!(locale_compare("a\u{1}b", "ab"), Ordering::Equal);
            assert_eq!(sorted(&["a b", "a\tb", "ab"]), ["a\tb", "a b", "ab"]);
        }

        #[test]
        fn latin1_accents_are_secondary_differences() {
            assert_eq!(
                sorted(&["é", "è", "ê", "ë", "e", "f"]),
                ["e", "é", "è", "ê", "ë", "f"]
            );
            assert_eq!(
                sorted(&["ã", "ä", "å", "â", "à", "á", "a"]),
                ["a", "á", "à", "â", "å", "ä", "ã"]
            );
            assert_eq!(sorted(&["éa", "eA", "Éa"]), ["eA", "éa", "Éa"]);
            assert_eq!(sorted(&["Ç", "ç", "C", "c"]), ["c", "C", "ç", "Ç"]);
        }

        #[test]
        fn latin1_ligatures_and_special_letters() {
            assert_eq!(sorted(&["æ", "ae", "af", "ad"]), ["ad", "ae", "æ", "af"]);
            assert_eq!(
                sorted(&["Æ", "æ", "AE", "ae", "Ae"]),
                ["ae", "Ae", "AE", "æ", "Æ"]
            );
            assert_eq!(sorted(&["ß", "ss", "st", "sr"]), ["sr", "ss", "ß", "st"]);
            assert_eq!(sorted(&["ð", "d", "e", "dz"]), ["d", "ð", "dz", "e"]);
            assert_eq!(sorted(&["þ", "z", "zz"]), ["z", "zz", "þ"]);
            assert_eq!(sorted(&["ø", "o", "oz", "õ"]), ["o", "õ", "ø", "oz"]);
        }
    }

    mod encode_uri_component {
        use super::*;

        // Vectors checked against Node's built-in `encodeURIComponent`.
        #[test]
        fn reserved_characters_and_space_are_encoded() {
            assert_eq!(
                encode_uri_component("/ ? # & = + $ , : ; @"),
                "%2F%20%3F%20%23%20%26%20%3D%20%2B%20%24%20%2C%20%3A%20%3B%20%40"
            );
            assert_eq!(encode_uri_component(" "), "%20");
        }

        #[test]
        fn non_ascii_is_encoded_as_utf8() {
            assert_eq!(encode_uri_component("é"), "%C3%A9");
            assert_eq!(encode_uri_component("😀"), "%F0%9F%98%80");
            assert_eq!(encode_uri_component("日本"), "%E6%97%A5%E6%9C%AC");
        }

        #[test]
        fn unreserved_marks_are_kept() {
            assert_eq!(encode_uri_component("!'()*"), "!'()*");
            assert_eq!(encode_uri_component("a-b_c.d~e9Z"), "a-b_c.d~e9Z");
            assert_eq!(encode_uri_component(""), "");
        }
    }

    mod utf16 {
        use super::*;

        #[test]
        fn len_counts_utf16_units() {
            assert_eq!(utf16_len(""), 0);
            assert_eq!(utf16_len("abc"), 3);
            assert_eq!(utf16_len("é"), 1);
            assert_eq!(utf16_len("😀"), 2);
            assert_eq!(utf16_len("a😀b"), 4);
        }

        #[test]
        fn prefix_of_ascii() {
            assert_eq!(utf16_prefix("hello", 3), "hel");
        }

        #[test]
        fn prefix_that_fits_exactly_is_the_whole_string() {
            assert_eq!(utf16_prefix("hello", 5), "hello");
            assert_eq!(utf16_prefix("a😀b", 4), "a😀b");
        }

        #[test]
        fn prefix_cut_through_a_non_bmp_character_drops_it() {
            assert_eq!(utf16_prefix("a😀b", 2), "a");
            assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        }

        #[test]
        fn prefix_of_zero_is_empty() {
            assert_eq!(utf16_prefix("hello", 0), "");
            assert_eq!(utf16_prefix("😀", 0), "");
        }

        #[test]
        fn prefix_past_the_end_is_the_whole_string() {
            assert_eq!(utf16_prefix("hi", 100), "hi");
            assert_eq!(utf16_prefix("", 5), "");
        }
    }
}
