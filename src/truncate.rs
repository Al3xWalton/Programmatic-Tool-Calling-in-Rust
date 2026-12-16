//! Port of packages/codemode/src/truncate.ts (codemode 0.5.9, 4d40001).
//!
//! Result truncation utilities.
//!
//! Tool and sandbox results can be large enough to blow a model's context
//! window. These cap the serialized size of a value while leaving small,
//! structured results intact so the model can still reason over them. They are
//! the default building blocks for a `transformResult` hook (see
//! `createCodemodeRuntime`).
//!
//! Structured values are truncated structurally: the output is always valid
//! JSON of the same shape, with the largest values cut first. A truncated
//! string ends with a marker, a truncated array ends with a marker element
//! counting the dropped items, and an object that had to lose entries carries a
//! marker entry naming the omitted keys. Every marker contains
//! `--- TRUNCATED ---` so callers and models can find them.

use std::borrow::Cow;

use serde_json::{Map, Value};

use crate::js::{json_stringify, to_locale_string};

// Rust port: JavaScript numbers go negative (a budget minus a suffix length,
// say) and `Math.floor` floors negatives. So every size and budget is an
// `i64`, and `Math.floor(a / b)` is `a.div_euclid(b)` (b is always positive),
// since Rust's `/` truncates toward zero. Lengths are UTF-16 lengths, as
// `string.length` is in JavaScript.

/// ~4 characters per token is a reasonable cross-model estimate.
const CHARS_PER_TOKEN: i64 = 4;
const DEFAULT_MAX_TOKENS: i64 = 6000;
const TRUNCATION_MARKER: &str = "--- TRUNCATED ---";
/// The least a string or container is worth keeping at (see `floor_size`). A
/// value that would get fewer serialized characters than this is dropped in
/// favour of its siblings rather than reduced to a bare marker.
const MIN_SLOT: i64 = 128;

/// The options of `truncate_response` and `truncate_result`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TruncateOptions {
    /// Maximum characters in the (serialized) output before truncation kicks in.
    /// Defaults to `max_tokens * 4`.
    pub max_chars: Option<usize>,
    /// Token budget used to derive the default `max_chars`. Defaults to 6000.
    pub max_tokens: Option<usize>,
}

/// `string.length`: the length in UTF-16 code units.
fn utf16_len(s: &str) -> i64 {
    s.encode_utf16().count() as i64
}

/// Slice a prefix without splitting a surrogate pair at the boundary.
// Rust port: `end` is a UTF-16 index. A Rust string never holds half a pair,
// so whole characters are kept while their UTF-16 length stays within `end`;
// that is what `end--` does for a pair that straddles the boundary.
fn slice_well(text: &str, end: i64) -> &str {
    let mut used = 0;
    for (i, c) in text.char_indices() {
        used += c.len_utf16() as i64;
        if used > end {
            return &text[..i];
        }
    }
    text
}

fn budget(options: Option<&TruncateOptions>) -> (i64, i64) {
    let clamp = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let max_tokens = options
        .and_then(|o| o.max_tokens)
        .map_or(DEFAULT_MAX_TOKENS, clamp);
    let max_chars = options
        .and_then(|o| o.max_chars)
        .map_or_else(|| max_tokens.saturating_mul(CHARS_PER_TOKEN), clamp);
    (max_chars, max_tokens)
}

/// Truncate a text response to a character budget, appending a marker that notes
/// the original size so the model knows the output was clipped. Returns the
/// input unchanged when it is within budget.
pub fn truncate_response(text: &str, options: Option<&TruncateOptions>) -> String {
    let (max_chars, max_tokens) = budget(options);
    let length = utf16_len(text);
    if length <= max_chars {
        return text.to_string();
    }

    // Math.ceil(length / 4), with a non-negative length.
    let estimated_tokens = (length + CHARS_PER_TOKEN - 1).div_euclid(CHARS_PER_TOKEN);
    format!(
        "{}\n\n{TRUNCATION_MARKER}\nResponse was ~{} tokens (limit: {}). Narrow the request to reduce response size.",
        slice_well(text, max_chars),
        to_locale_string(estimated_tokens),
        to_locale_string(max_tokens),
    )
}

/// Truncate a structured result. Strings are truncated directly. Other values
/// pass through unchanged (same reference) when their JSON serialization is
/// within budget. When oversized, the value is shrunk structurally — largest
/// values first, deepest last — so the model gets a bounded value that is still
/// valid JSON of the original shape, with markers where content was cut.
///
/// Values that can't be serialized (cycles, bigint, `undefined`) are returned
/// unchanged.
// Rust port: "the same reference" is `Cow::Borrowed`. A `serde_json::Value`
// can't hold a cycle, a bigint or `undefined`, so the can't-serialize case
// (and its `try`/`catch`) never arises and is left out.
pub fn truncate_result<'a>(value: &'a Value, options: Option<&TruncateOptions>) -> Cow<'a, Value> {
    if let Value::String(s) = value {
        return Cow::Owned(Value::String(truncate_response(s, options)));
    }

    let serialized = json_stringify(value);

    let (max_chars, _) = budget(options);
    if utf16_len(&serialized) <= max_chars {
        return Cow::Borrowed(value);
    }

    // Rust port: the TypeScript re-parses `JSON.parse(serialized)` so that
    // `toJSON`, class instances and `undefined` members are seen in their
    // serialized form. A `serde_json::Value` is already in that form (the only
    // effect of a re-parse would be numbers becoming f64), so `shrink` works
    // on the value itself and returns a new one; `value` is never changed.
    let shrunk = shrink(value, max_chars);
    // `shrink` honours its budget for anything a container can hold; only a
    // scalar (a number too long for the budget) can still miss it.
    if size(&shrunk) <= max_chars {
        Cow::Owned(shrunk)
    } else {
        Cow::Owned(Value::String(truncate_response(&serialized, options)))
    }
}

// ---------------------------------------------------------------------------
// Structural shrinking
// ---------------------------------------------------------------------------
//
// Every `shrink*` below returns a value whose compact serialization fits the
// budget it was given, provided the budget can hold an empty container (2
// chars). Containers share their budget by water-filling: each child is owed
// at least its floor (`floor_size`), small children keep their full size, and
// the largest children absorb the cut. A container only drops children when
// even their floors cannot fit — arrays drop from the tail (order carries
// meaning), objects drop their largest values first (keys are all meaningful).

// Rust port: the TypeScript's `Json` type is `serde_json::Value`.

/// Serialized size in characters (compact JSON).
fn size(value: &Value) -> i64 {
    utf16_len(&json_stringify(value))
}

/// The serialized size of a string.
fn size_str(s: &str) -> i64 {
    size(&Value::String(s.to_string()))
}

/// Only strings and containers can give up characters; scalars are atomic.
fn shrinkable(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Array(_) | Value::Object(_))
}

/// `Math.min(chars, MIN_SLOT, Math.max(2, Math.floor(maxChars / 2)))`.
fn slot_floor(chars: i64, max_chars: i64) -> i64 {
    chars.min(MIN_SLOT).min(2.max(max_chars.div_euclid(2)))
}

/// The least budget a value is kept at; a scalar must fit whole. The floor
/// never exceeds half the container's own budget, so tiny budgets still keep
/// something rather than nothing.
fn floor_size(value: &Value, max_chars: i64) -> i64 {
    let full = size(value);
    if shrinkable(value) {
        slot_floor(full, max_chars)
    } else {
        full
    }
}

fn shrink(value: &Value, max_chars: i64) -> Value {
    if size(value) <= max_chars {
        return value.clone();
    }
    match value {
        Value::String(s) => Value::String(shrink_string(s, max_chars)),
        Value::Array(items) => Value::Array(shrink_array(items, max_chars)),
        Value::Object(map) => Value::Object(shrink_object(map, max_chars)),
        _ => value.clone(),
    }
}

fn shrink_string(value: &str, max_chars: i64) -> String {
    let suffix = format!(
        " {TRUNCATION_MARKER} {} chars",
        to_locale_string(utf16_len(value))
    );
    let mut keep = 0.max(max_chars - utf16_len(&suffix) - 2);
    let mut out = format!("{}{suffix}", slice_well(value, keep));
    // Escapes inflate the serialized form; back off until it fits.
    while keep > 0 && size_str(&out) > max_chars {
        keep = 0.max(keep - (size_str(&out) - max_chars));
        out = format!("{}{suffix}", slice_well(value, keep));
    }
    // No room for a prefix and the size note: keep as much of the marker as fits.
    if size_str(&out) <= max_chars {
        out
    } else {
        slice_well(TRUNCATION_MARKER, 0.max(max_chars - 2)).to_string()
    }
}

/// Share `available` characters across values by water-filling: values are
/// admitted smallest first, each taking the lesser of its full size and an
/// equal share of what is left. Requires `available >= Σ floor_size(values)`;
/// then every value receives at least its floor.
fn allocate(values: &[&Value], available: i64) -> Vec<i64> {
    let sizes: Vec<i64> = values.iter().map(|v| size(v)).collect();
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    // `sort` is stable in JavaScript, as `sort_by` is in Rust.
    order.sort_by(|&a, &b| sizes[a].cmp(&sizes[b]));
    let mut allocation = vec![0; values.len()];
    let mut remaining = available;
    let mut count = values.len() as i64;
    for i in order {
        let alloc = sizes[i].min(remaining.div_euclid(count));
        allocation[i] = alloc;
        remaining -= alloc;
        count -= 1;
    }
    allocation
}

fn shrink_array(items: &[Value], max_chars: i64) -> Vec<Value> {
    let marker = |dropped: i64| {
        format!(
            "{TRUNCATION_MARKER} {} more items",
            to_locale_string(dropped)
        )
    };
    let floors: Vec<i64> = items
        .iter()
        .map(|item| floor_size(item, max_chars))
        .collect();
    let skeleton = |count: i64| 2 + 0.max(count - 1);

    // Keep everything when every floor fits.
    let mut keep = items.len();
    if floors.iter().sum::<i64>() + skeleton(keep as i64) > max_chars {
        // Otherwise keep the longest prefix whose floors fit beside a tail marker
        // (sized for the largest possible count, so the real one always fits).
        let tail = size_str(&marker(items.len() as i64)) + 1;
        let mut used = skeleton(0) + tail;
        keep = 0;
        // `used + floors[keep] + 1 <= max_chars`, as clippy prefers it.
        while keep < items.len() && used + floors[keep] < max_chars {
            used += floors[keep] + 1;
            keep += 1;
        }
    }

    let kept = &items[..keep];
    let dropped = (items.len() - keep) as i64;
    let tail = if dropped > 0 {
        size_str(&marker(dropped)) + if keep > 0 { 1 } else { 0 }
    } else {
        0
    };
    let kept_refs: Vec<&Value> = kept.iter().collect();
    let allocation = allocate(&kept_refs, max_chars - skeleton(keep as i64) - tail);
    let mut out: Vec<Value> = kept
        .iter()
        .zip(&allocation)
        .map(|(item, &alloc)| shrink(item, alloc))
        .collect();
    if dropped > 0 {
        let mut with_marker = out.clone();
        with_marker.push(Value::String(marker(dropped)));
        if size(&Value::Array(with_marker)) <= max_chars {
            out.push(Value::String(marker(dropped)));
        }
    }
    out
}

fn shrink_object(value: &Map<String, Value>, max_chars: i64) -> Map<String, Value> {
    let entries: Vec<(&String, &Value)> = value.iter().collect();
    // The marker entry must not shadow a real key.
    let mut marker_key = TRUNCATION_MARKER.to_string();
    while value.contains_key(&marker_key) {
        marker_key.push(' ');
    }
    let key_cost = |key: &str| size_str(key) + 1;
    let floors: Vec<i64> = entries
        .iter()
        .map(|(k, v)| key_cost(k) + floor_size(v, max_chars))
        .collect();
    let floor_of = |chars: i64| slot_floor(chars, max_chars);

    // Drop the largest values first, only until the remaining floors fit. Costs
    // are tracked incrementally so a wide object stays linear in its key count;
    // the marker note's cost is derived arithmetically from the omitted names.
    let value_sizes: Vec<i64> = entries.iter().map(|(_, v)| size(v)).collect();
    let mut by_value_size: Vec<usize> = (0..entries.len()).collect();
    by_value_size.sort_by(|&a, &b| value_sizes[b].cmp(&value_sizes[a]));
    let mut dropped = vec![false; entries.len()];
    let mut dropped_count: i64 = 0;
    let mut present = entries.len() as i64;
    let mut floors_sum: i64 = floors.iter().sum();
    let mut names_length: i64 = 0;
    let marker_key_cost = key_cost(&marker_key);
    let note_length = |dropped_count: i64, names_length: i64| {
        utf16_len(&format!(
            "{} keys omitted: ",
            to_locale_string(dropped_count)
        )) + names_length
            + 2 * (dropped_count - 1)
    };
    let cost = |dropped_count: i64, present: i64, floors_sum: i64, names_length: i64| {
        let marker = if dropped_count > 0 {
            marker_key_cost + floor_of(note_length(dropped_count, names_length) + 2)
        } else {
            0
        };
        let count = present + if dropped_count > 0 { 1 } else { 0 };
        2 + 0.max(count - 1) + floors_sum + marker
    };
    for i in by_value_size {
        if cost(dropped_count, present, floors_sum, names_length) <= max_chars {
            break;
        }
        dropped[i] = true;
        dropped_count += 1;
        present -= 1;
        floors_sum -= floors[i];
        names_length += size_str(entries[i].0) - 2;
    }

    let kept: Vec<(&String, &Value)> = entries
        .iter()
        .zip(&dropped)
        .filter(|(_, d)| !**d)
        .map(|(e, _)| *e)
        .collect();
    // Ascending by index, as the JavaScript sorts the set's indices.
    let omitted: Vec<&str> = entries
        .iter()
        .zip(&dropped)
        .filter(|(_, d)| **d)
        .map(|((k, _), _)| k.as_str())
        .collect();
    let note = format!(
        "{} keys omitted: {}",
        to_locale_string(omitted.len() as i64),
        omitted.join(", ")
    );
    if cost(dropped_count, present, floors_sum, names_length) > max_chars {
        // Not even the marker fits at its floor: keep as much of it as there is
        // room for, or nothing.
        let room = max_chars - 2 - marker_key_cost;
        let mut out = Map::new();
        if room >= 2 {
            out.insert(marker_key, shrink(&Value::String(note), room));
        }
        return out;
    }
    let note_value = Value::String(note);
    let mut all: Vec<(&str, &Value)> = kept.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    if !omitted.is_empty() {
        all.push((&marker_key, &note_value));
    }
    let fixed = 2 + 0.max(all.len() as i64 - 1) + all.iter().map(|(k, _)| key_cost(k)).sum::<i64>();
    // The note is shrunk like any other value, so it can never overshoot.
    let values: Vec<&Value> = all.iter().map(|(_, v)| *v).collect();
    let allocation = allocate(&values, max_chars - fixed);
    let mut out = Map::new();
    for ((k, v), alloc) in all.iter().zip(&allocation) {
        out.insert((*k).to_string(), shrink(v, *alloc));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chars(n: usize) -> TruncateOptions {
        TruncateOptions {
            max_chars: Some(n),
            max_tokens: None,
        }
    }

    fn as_object(value: &Value) -> &Map<String, Value> {
        value.as_object().expect("an object")
    }

    mod truncate_response {
        use super::*;

        #[test]
        fn returns_short_text_unchanged() {
            assert_eq!(truncate_response("hello", None), "hello");
        }

        #[test]
        fn truncates_and_appends_a_marker_noting_the_original_size() {
            let text = "x".repeat(100);
            let out = truncate_response(&text, Some(&chars(10)));
            assert!(out.starts_with(&"x".repeat(10)));
            assert!(out.contains("--- TRUNCATED ---"));
            assert!(utf16_len(&out) < utf16_len(&text) + 200);
        }

        #[test]
        fn derives_the_char_budget_from_a_token_budget() {
            // 2 tokens * 4 chars/token = 8 chars.
            let options = TruncateOptions {
                max_chars: None,
                max_tokens: Some(2),
            };
            let out = truncate_response(&"y".repeat(50), Some(&options));
            assert!(out.starts_with(&"y".repeat(8)));
            assert!(out.contains("--- TRUNCATED ---"));
        }
    }

    mod truncate_result {
        use super::*;

        #[test]
        fn truncates_string_values_directly() {
            let value = json!("z".repeat(100));
            let out = truncate_result(&value, Some(&chars(10)));
            assert!(out.is_string());
            assert!(out.as_str().unwrap().contains("--- TRUNCATED ---"));
        }

        #[test]
        fn returns_small_structured_values_unchanged_same_reference() {
            let value = json!({"a": 1, "b": [2, 3]});
            let out = truncate_result(&value, Some(&chars(1000)));
            match out {
                Cow::Borrowed(r) => assert!(std::ptr::eq(r, &value)),
                Cow::Owned(_) => panic!("expected the same reference"),
            }
        }

        #[test]
        fn keeps_oversized_structured_values_as_valid_json_of_the_same_shape() {
            let items: Vec<Value> = (0..500).map(|i| json!({"i": i})).collect();
            let value = json!({"items": items});
            let out = truncate_result(&value, Some(&chars(120)));
            assert!(size(&out) <= 120);
            let out_items = out["items"].as_array().expect("an array");
            let last = out_items.last().unwrap().as_str().expect("a marker string");
            // /^--- TRUNCATED --- \d+ more items$/
            let count = last
                .strip_prefix("--- TRUNCATED --- ")
                .and_then(|s| s.strip_suffix(" more items"))
                .expect("marker shape");
            assert!(!count.is_empty() && count.chars().all(|c| c.is_ascii_digit()));
            let n = out_items.len() - 1;
            assert_eq!(&out_items[..n], &value["items"].as_array().unwrap()[..n]);
        }

        #[test]
        fn cuts_the_largest_values_first_and_leaves_small_siblings_intact() {
            let value = json!({
                "schema": "fixture_v1",
                "count": 3,
                "rows": [{"detail": "x".repeat(70_000)}, {"detail": "small"}]
            });
            let out = truncate_result(&value, Some(&chars(2_000)));
            assert!(size(&out) <= 2_000);
            assert_eq!(out["schema"], "fixture_v1");
            assert_eq!(out["count"], 3);
            assert_eq!(out["rows"].as_array().unwrap().len(), 2);
            // /^x+ --- TRUNCATED --- 70,000 chars$/
            let detail = out["rows"][0]["detail"].as_str().unwrap();
            let xs = detail
                .strip_suffix(" --- TRUNCATED --- 70,000 chars")
                .expect("suffix");
            assert!(!xs.is_empty() && xs.chars().all(|c| c == 'x'));
            assert_eq!(out["rows"][1]["detail"], "small");
        }

        #[test]
        fn drops_object_entries_largest_first_only_when_values_cannot_share_the_budget() {
            let value = json!({
                "id": "abc",
                "blob": "b".repeat(5_000),
                "text": "t".repeat(5_000),
                "n": 1
            });
            // Room for the skeleton, both strings at a reasonable preview, and the id.
            let roomy = truncate_result(&value, Some(&chars(400)));
            let mut keys: Vec<&String> = as_object(&roomy).keys().collect();
            keys.sort();
            assert_eq!(keys, ["blob", "id", "n", "text"]);
            assert!(size(&roomy) <= 400);

            // Not enough room for both strings: the largest goes, the rest survive.
            let tight = truncate_result(&value, Some(&chars(110)));
            assert!(size(&tight) <= 110);
            assert_eq!(tight["id"], "abc");
            assert_eq!(tight["n"], 1);
            assert!(
                tight["--- TRUNCATED ---"]
                    .as_str()
                    .unwrap()
                    .contains("keys omitted: ")
            );
        }

        #[test]
        fn recurses_so_a_nested_log_of_calls_keeps_every_call_but_bounds_each_result() {
            let calls: Vec<Value> = (0..20)
                .map(|i| {
                    let rows: Vec<Value> = (0..50).map(|r| json!({"r": r, "i": i})).collect();
                    json!({"seq": i, "method": "sql.query", "result": {"rows": rows}})
                })
                .collect();
            let value = Value::Array(calls);
            let out = truncate_result(&value, Some(&chars(3_000)));
            assert!(size(&out) <= 3_000);
            let kept: Vec<&Value> = out
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c.is_object())
                .collect();
            assert!(kept.len() > 5);
            for call in kept {
                assert_eq!(call["method"], "sql.query");
                assert!(call["result"]["rows"].is_array());
            }
        }

        #[test]
        fn returns_a_bounded_empty_container_when_nothing_can_fit() {
            let value = json!({"a": [1, 2, 3], "b": {"c": "x"}});
            let out = truncate_result(&value, Some(&chars(8)));
            assert_eq!(*out, json!({}));
        }

        #[test]
        fn keeps_a_prefix_that_fits_instead_of_dropping_everything() {
            // A large first element beside tiny siblings: all three survive, the big
            // one carries the cut.
            let value = json!([{"id": 1, "note": "n".repeat(4000)}, {"id": 2}, {"id": 3}]);
            let rows = truncate_result(&value, Some(&chars(80)));
            assert!(size(&rows) <= 80);
            let ids: Vec<&Value> = rows.as_array().unwrap().iter().map(|r| &r["id"]).collect();
            assert_eq!(ids, [&json!(1), &json!(2), &json!(3)]);

            let value = json!(["x".repeat(1000), 5]);
            let mixed = truncate_result(&value, Some(&chars(60)));
            assert!(size(&mixed) <= 60);
            assert_eq!(mixed[1], 5);
            assert!(mixed[0].as_str().unwrap().contains("--- TRUNCATED ---"));
        }

        #[test]
        fn keeps_a_long_list_of_small_records_structural_at_the_default_budget() {
            let rows: Vec<Value> = (0..450)
                .map(|i| {
                    json!({
                        "id": i,
                        "name": format!("customer_{i}"),
                        "email": format!("a{i}@example.com"),
                        "status": "active"
                    })
                })
                .collect();
            let value = json!({"schema": "f", "rows": rows});
            let out = truncate_result(&value, None);
            assert!(out.is_object());
            assert_eq!(out["schema"], "f");
            assert!(size(&out) <= 24_000);
            let out_rows = out["rows"].as_array().unwrap();
            assert!(out_rows.len() > 100);
            let n = out_rows.len() - 1;
            assert_eq!(&out_rows[..n], &value["rows"].as_array().unwrap()[..n]);
        }

        #[test]
        fn never_lets_a_nested_marker_overshoot_its_slot() {
            let mut nested = Map::new();
            for i in 0..6 {
                nested.insert(format!("{}{i}", "k".repeat(60)), json!("v".repeat(200)));
            }
            let value = json!({"small": "ok", "nested": nested, "pad": "p".repeat(5000)});
            let out = truncate_result(&value, Some(&chars(400)));
            assert!(out.is_object());
            assert_eq!(out["small"], "ok");
            assert!(size(&out) <= 400);
        }

        #[test]
        fn does_not_shadow_a_real_key_named_like_the_marker() {
            let value = json!({
                "--- TRUNCATED ---": "real",
                "big": "b".repeat(5000),
                "other": "o".repeat(5000)
            });
            let out = truncate_result(&value, Some(&chars(100)));
            assert_eq!(out["--- TRUNCATED ---"], "real");
            assert!(size(&out) <= 100);
        }

        #[test]
        fn bounds_the_omitted_key_note_and_stays_linear_on_wide_objects() {
            let mut wide = Map::new();
            for i in 0..20_000 {
                wide.insert(format!("property_number_{i}"), json!("v".repeat(40)));
            }
            let value = Value::Object(wide);
            let started = std::time::Instant::now();
            let out = truncate_result(&value, Some(&chars(300)));
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            assert!(out.is_object());
            assert!(size(&out) <= 300);
            assert!(
                out["--- TRUNCATED ---"]
                    .as_str()
                    .unwrap()
                    .contains("keys omitted")
            );
        }

        #[test]
        fn honours_the_budget_for_any_structured_input() {
            struct Rng(u64);
            impl Rng {
                // seed = (seed * 1664525 + 1013904223) % 4294967296; the
                // products stay below 2^53, so this is exact.
                fn next(&mut self) -> f64 {
                    self.0 = (self.0 * 1664525 + 1013904223) % 4294967296;
                    self.0 as f64 / 4294967296.0
                }
            }
            fn gen_value(rng: &mut Rng, depth: u32) -> Value {
                let t = rng.next();
                if depth > 3 || t < 0.25 {
                    return if t < 0.1 {
                        json!((rng.next() * 1e9).floor() as u64)
                    } else {
                        json!("s\u{e9}".repeat((rng.next() * 150.0).floor() as usize))
                    };
                }
                if t < 0.6 {
                    let length = (rng.next() * 12.0).floor() as usize;
                    return Value::Array((0..length).map(|_| gen_value(rng, depth + 1)).collect());
                }
                let mut o = Map::new();
                let mut i = 0;
                while (i as f64) < rng.next() * 8.0 {
                    o.insert(format!("k{i}"), gen_value(rng, depth + 1));
                    i += 1;
                }
                Value::Object(o)
            }

            let mut rng = Rng(42);
            for _ in 0..2000 {
                let value = gen_value(&mut rng, 0);
                if !(value.is_object() || value.is_array()) {
                    continue;
                }
                let max_chars = 16 + (rng.next() * 600.0).floor() as usize;
                let out = truncate_result(&value, Some(&chars(max_chars)));
                assert!(out.is_object() || out.is_array());
                assert!(size(&out) <= max_chars as i64);
            }
        }

        // Rust port: not ported: "sees values the way they serialize": it
        // needs a Date (toJSON) and an `undefined` member, which a
        // `serde_json::Value` cannot hold; the value is already in its
        // serialized form.

        // Rust port: not ported: "leaves non-serializable values unchanged":
        // cycles and `undefined` cannot exist in a `serde_json::Value`.
    }

    mod surrogate_pairs {
        use super::*;

        // Rust port: a Rust string is always well formed, so instead of the
        // TypeScript's `isWellFormed` check these assert that no U+FFFD
        // appears, that the kept prefix is only whole emoji, and that the
        // length bound holds.

        #[test]
        fn truncate_response_does_not_split_a_surrogate_pair() {
            let text = format!("a{}", "😀".repeat(20));
            let out = truncate_response(&text, Some(&chars(10)));
            assert!(!out.contains('\u{fffd}'));
            let prefix = out.split("\n\n--- TRUNCATED ---").next().unwrap();
            assert_eq!(prefix, format!("a{}", "😀".repeat(4)));
            assert!(utf16_len(prefix) <= 10);
        }

        #[test]
        fn truncate_result_does_not_split_a_surrogate_pair() {
            let value = json!({"data": format!("a\n{}", "😀".repeat(60))});
            let out = truncate_result(&value, Some(&chars(50)));
            let data = out["data"].as_str().unwrap();
            assert!(!data.contains('\u{fffd}'));
            let prefix = data.split(" --- TRUNCATED ---").next().unwrap();
            let emoji = prefix.strip_prefix("a\n").expect("leading a and newline");
            assert!(emoji.chars().all(|c| c == '😀'));
            assert!(size(&out) <= 50);
        }
    }

    // Rust port: extra tests (not in truncate.test.ts)

    mod extra {
        use super::*;

        #[test]
        fn slice_well_never_splits_a_pair_at_the_boundary() {
            let text = "a😀b";
            // UTF-16: a=0, emoji=1..3, b=3.
            assert_eq!(slice_well(text, 0), "");
            assert_eq!(slice_well(text, 1), "a");
            assert_eq!(slice_well(text, 2), "a");
            assert_eq!(slice_well(text, 3), "a😀");
            assert_eq!(slice_well(text, 4), "a😀b");
            assert_eq!(slice_well(text, 100), "a😀b");
            assert_eq!(slice_well(text, -5), "");
        }

        #[test]
        fn shrink_string_fits_when_escapes_inflate_the_size() {
            for raw in ["\"".repeat(500), "\n".repeat(500), "\\\u{1}".repeat(300)] {
                for max in [20, 60, 100, 300] {
                    let out = shrink_string(&raw, max);
                    assert!(size_str(&out) <= max, "{max}: {out:?}");
                }
            }
            let out = shrink_string(&"\"".repeat(500), 100);
            assert!(out.ends_with(" --- TRUNCATED --- 500 chars"));
        }

        #[test]
        fn a_tiny_budget_where_the_suffix_does_not_fit_keeps_part_of_the_marker() {
            // max - suffix.length - 2 is negative here.
            let out = shrink_string(&"w".repeat(1000), 10);
            assert_eq!(out, "--- TRUN");
            assert_eq!(size_str(&out), 10);
            assert_eq!(shrink_string(&"w".repeat(1000), 2), "");
        }

        #[test]
        fn marker_like_keys_are_never_shadowed() {
            let value = json!({
                "--- TRUNCATED ---": "one",
                "--- TRUNCATED --- ": "two",
                "big": "b".repeat(5000),
                "huge": "h".repeat(9000)
            });
            let out = truncate_result(&value, Some(&chars(150)));
            assert!(size(&out) <= 150);
            let obj = as_object(&out);
            assert_eq!(obj["--- TRUNCATED ---"], "one");
            assert_eq!(obj["--- TRUNCATED --- "], "two");
            if obj.contains_key("big") && obj.contains_key("huge") {
                return;
            }
            let note = obj["--- TRUNCATED ---  "].as_str().unwrap();
            assert!(note.contains("keys omitted"));
        }

        #[test]
        fn numbers_are_counted_at_their_javascript_length() {
            // JavaScript prints 1.0 as "1": 100 of them make 201 characters.
            let value = Value::Array(vec![json!(1.0); 100]);
            assert_eq!(size(&value), 201);
            assert!(matches!(
                truncate_result(&value, Some(&chars(201))),
                Cow::Borrowed(_)
            ));
            let out = truncate_result(&value, Some(&chars(200)));
            assert!(matches!(out, Cow::Owned(_)));
            assert!(size(&out) <= 200);
        }

        #[test]
        fn a_scalar_that_cannot_fit_falls_back_to_a_clipped_text() {
            let value = json!(1.2345678901234567e+25);
            let out = truncate_result(&value, Some(&chars(5)));
            assert!(
                out.as_str()
                    .unwrap()
                    .starts_with("1.234\n\n--- TRUNCATED ---")
            );
        }
    }
}
