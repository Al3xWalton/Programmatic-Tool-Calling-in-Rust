//! Port of packages/codemode/src/connectors/search.ts (codemode 0.5.9, 4d40001).
//!
//! Executor-style ranked search over connector methods and saved snippets.
//!
//! Normalizes camelCase, snake_case, dots, and path separators into tokens,
//! scores fields by weight, requires token coverage, and sorts by score.

use std::collections::HashSet;

use super::types::{ConnectorDescription, SearchKind, SearchOutput, SearchResult};
use crate::js::{js_trim, locale_compare};
use crate::snippet::Snippet;

const SEARCH_RESULT_LIMIT: usize = 50;

// Rust port: `FIELD_WEIGHTS` is an object of four numbers; here four consts.
const WEIGHT_PATH: i64 = 12;
const WEIGHT_CONNECTOR: i64 = 8;
const WEIGHT_METHOD: i64 = 10;
const WEIGHT_DESCRIPTION: i64 = 5;

// Rust port: `value.replace(/([a-z0-9])([A-Z])/g, "$1 $2")`, scanned by hand
// (the `regex` crate is not used). A match takes both characters, so the
// upper-case letter just matched cannot start the next match: "aBC" gives
// "a BC". Only ASCII letters and digits count.
fn split_camel_case(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len() + 4);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if (c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars
                .get(i + 1)
                .is_some_and(|next| next.is_ascii_uppercase())
        {
            out.push(c);
            out.push(' ');
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

// Rust port: `.replace(/[_./:-]+/g, " ")`, by hand: each maximal run of those
// five characters becomes one space.
fn collapse_separators(value: &str) -> String {
    let is_separator = |c: char| matches!(c, '_' | '.' | '/' | ':' | '-');
    let mut out = String::with_capacity(value.len());
    let mut in_run = false;
    for c in value.chars() {
        if is_separator(c) {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

// Rust port: `toLowerCase` is `str::to_lowercase` (full Unicode lower-casing,
// not locale-sensitive in JavaScript), and `trim` is `js_trim`.
fn normalize_search_text(value: &str) -> String {
    let lowered = collapse_separators(&split_camel_case(value)).to_lowercase();
    js_trim(&lowered).to_string()
}

// Rust port: `.split(/[^a-z0-9]+/).map(trim).filter(Boolean)` comes to the
// maximal runs of `[a-z0-9]` in the normalized text. After lower-casing, any
// non-ASCII letter is a separator.
fn tokenize(value: &str) -> Vec<String> {
    normalize_search_text(value)
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

struct PreparedField {
    raw: String,
    tokens: Vec<String>,
}

fn prepare_field(value: Option<&str>) -> PreparedField {
    let value = value.unwrap_or("");
    PreparedField {
        raw: normalize_search_text(value),
        tokens: tokenize(value),
    }
}

struct FieldScore<'a> {
    score: i64,
    matched_tokens: HashSet<&'a str>,
    exact_phrase: bool,
}

fn score_field<'a>(
    query: &str,
    query_tokens: &'a [String],
    field: &PreparedField,
    weight: i64,
) -> FieldScore<'a> {
    if field.raw.is_empty() {
        return FieldScore {
            score: 0,
            matched_tokens: HashSet::new(),
            exact_phrase: false,
        };
    }

    let mut score = 0;
    let mut matched_tokens = HashSet::new();
    let exact_phrase = !query.is_empty() && field.raw.contains(query);

    if !query.is_empty() {
        if field.raw == query {
            score += weight * 14;
        } else if field.raw.starts_with(query) {
            score += weight * 9;
        } else if exact_phrase {
            score += weight * 6;
        }
    }

    for token in query_tokens {
        if field.tokens.contains(token) {
            score += weight * 4;
            matched_tokens.insert(token.as_str());
        } else if field
            .tokens
            .iter()
            .any(|c| c.starts_with(token.as_str()) || token.starts_with(c.as_str()))
        {
            score += weight * 2;
            matched_tokens.insert(token.as_str());
        } else if field.raw.contains(token.as_str()) {
            score += weight;
            matched_tokens.insert(token.as_str());
        }
    }

    FieldScore {
        score,
        matched_tokens,
        exact_phrase,
    }
}

struct SearchableItem {
    path: String,
    connector: String,
    method: String,
    description: Option<String>,
    requires_approval: bool,
    kind: SearchKind,
}

fn score_match(item: &SearchableItem, query: &str) -> Option<SearchResult> {
    let normalized_query = normalize_search_text(query);
    let query_tokens = tokenize(query);
    if normalized_query.is_empty() || query_tokens.is_empty() {
        return None;
    }

    let fields = [
        score_field(
            &normalized_query,
            &query_tokens,
            &prepare_field(Some(&item.path)),
            WEIGHT_PATH,
        ),
        score_field(
            &normalized_query,
            &query_tokens,
            &prepare_field(Some(&item.connector)),
            WEIGHT_CONNECTOR,
        ),
        score_field(
            &normalized_query,
            &query_tokens,
            &prepare_field(Some(&item.method)),
            WEIGHT_METHOD,
        ),
        score_field(
            &normalized_query,
            &query_tokens,
            &prepare_field(item.description.as_deref()),
            WEIGHT_DESCRIPTION,
        ),
    ];

    let mut matched_tokens: HashSet<&str> = HashSet::new();
    let mut score: i64 = 0;
    let mut exact_phrase = false;

    for field in fields {
        score += field.score;
        exact_phrase = exact_phrase || field.exact_phrase;
        matched_tokens.extend(field.matched_tokens);
    }

    if matched_tokens.is_empty() {
        return None;
    }

    // `matched_tokens` is a set, but `query_tokens` keeps duplicates, so a
    // query that repeats a word can never reach full coverage ("items items").
    let coverage = matched_tokens.len() as f64 / query_tokens.len() as f64;
    let minimum_coverage = if query_tokens.len() <= 2 { 1.0 } else { 0.6 };
    if coverage < minimum_coverage && !exact_phrase {
        return None;
    }

    if coverage == 1.0 {
        score += 25;
    } else {
        // Rust port: `Math.round` rounds halves up; `f64::round` rounds them
        // away from zero, which is the same for these positive values.
        score += (coverage * 10.0).round() as i64;
    }

    let path_tokens = tokenize(&item.path);
    let method_tokens = tokenize(&item.method);
    if path_tokens.first() == query_tokens.first() || method_tokens.first() == query_tokens.first()
    {
        score += 8;
    }

    if normalize_search_text(&item.path) == normalized_query
        || normalize_search_text(&item.method) == normalized_query
    {
        score += 20;
    }

    Some(SearchResult {
        path: item.path.clone(),
        connector: item.connector.clone(),
        method: item.method.clone(),
        description: item.description.clone(),
        requires_approval: item.requires_approval.then_some(true),
        kind: item.kind,
        score,
    })
}

pub fn search_connectors(
    query: &str,
    descriptions: &[ConnectorDescription],
    snippets: Option<&[Snippet]>,
) -> SearchOutput {
    let mut items: Vec<SearchableItem> = Vec::new();

    for desc in descriptions {
        for (method_name, descriptor) in &desc.descriptors {
            items.push(SearchableItem {
                path: format!("{}.{}", desc.name, method_name),
                connector: desc.name.clone(),
                method: method_name.clone(),
                description: descriptor.description.clone(),
                requires_approval: desc
                    .annotations
                    .as_ref()
                    .and_then(|annotations| annotations.get(method_name))
                    .and_then(|annotation| annotation.requires_approval)
                    .unwrap_or(false),
                kind: SearchKind::Method,
            });
        }
    }

    if let Some(snippets) = snippets {
        for snippet in snippets {
            items.push(SearchableItem {
                path: snippet.name.clone(),
                connector: "snippet".to_string(),
                method: snippet.name.clone(),
                description: Some(snippet.description.clone()),
                requires_approval: false,
                kind: SearchKind::Snippet,
            });
        }
    }

    let mut ranked: Vec<SearchResult> = items
        .iter()
        .filter_map(|item| score_match(item, query))
        .collect();
    // Rust port: `Vec::sort_by` is stable, as `Array.prototype.sort` is, so
    // results that tie on score and path keep their input order.
    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| locale_compare(&a.path, &b.path))
    });

    let total = ranked.len();
    ranked.truncate(SEARCH_RESULT_LIMIT);

    SearchOutput {
        results: ranked,
        total,
        truncated: total > SEARCH_RESULT_LIMIT,
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use serde_json::json;

    use super::*;
    use crate::connectors::types::{Replay, ToolAnnotations};
    use crate::json_schema_types::{JsonSchemaToolDescriptor, JsonSchemaToolDescriptors};

    // Rust port: extra tests (not in search.test.ts; the TypeScript has none)

    fn connector(
        name: &str,
        methods: &[(&str, Option<&str>)],
        annotations: &[(&str, ToolAnnotations)],
    ) -> ConnectorDescription {
        let mut descriptors = JsonSchemaToolDescriptors::new();
        for (method, description) in methods {
            descriptors.insert(
                method.to_string(),
                JsonSchemaToolDescriptor {
                    description: description.map(str::to_string),
                    input_schema: json!({"type": "object"}),
                    output_schema: None,
                },
            );
        }
        let annotations: IndexMap<String, ToolAnnotations> = annotations
            .iter()
            .map(|(name, a)| (name.to_string(), a.clone()))
            .collect();
        ConnectorDescription {
            name: name.to_string(),
            instructions: None,
            descriptors,
            annotations: Some(annotations),
        }
    }

    fn approval() -> ToolAnnotations {
        ToolAnnotations {
            requires_approval: Some(true),
            replay: None,
        }
    }

    fn github() -> ConnectorDescription {
        connector("github", &[("createIssue", Some("Create an issue."))], &[])
    }

    fn items() -> ConnectorDescription {
        connector(
            "items",
            &[
                ("listItems", Some("List all items.")),
                ("createItem", Some("Create an item.")),
            ],
            &[("createItem", approval())],
        )
    }

    fn scores(query: &str, descriptions: &[ConnectorDescription]) -> Vec<(String, i64)> {
        search_connectors(query, descriptions, None)
            .results
            .into_iter()
            .map(|r| (r.path, r.score))
            .collect()
    }

    fn score_of(query: &str, descriptions: &[ConnectorDescription]) -> i64 {
        let found = scores(query, descriptions);
        assert_eq!(found.len(), 1, "{query}: {found:?}");
        found[0].1
    }

    // Hand-derived. Item: path "github.createIssue" (normalized raw
    // "github create issue", tokens github/create/issue), connector "github",
    // method "createIssue" (raw "create issue"), description "Create an
    // issue." (raw "create an issue"). Weights: path 12, connector 8,
    // method 10, description 5.

    #[test]
    fn exact_name_hit_scores_517() {
        // Query "github.createIssue" -> "github create issue", 3 tokens.
        // path:        raw == query     12*14 = 168
        //              3 tokens in tokens  3 * 12*4 = 144           -> 312
        // connector:   github in tokens    8*4 = 32                -> 32
        // method:      create, issue       2 * 10*4 = 80           -> 80
        // description: create, issue       2 * 5*4 = 40            -> 40
        // sum 464; coverage 3/3 = 1 -> +25 = 489
        // first token: path token[0] "github" == "github" -> +8 = 497
        // exact name: normalize(path) == query -> +20 = 517
        assert_eq!(score_of("github.createIssue", &[github()]), 517);
    }

    #[test]
    fn prefix_hit_scores_333() {
        // Query "github", 1 token.
        // path:      raw starts with query  12*9 = 108; token in tokens 48 -> 156
        // connector: raw == query           8*14 = 112; token 8*4 = 32   -> 144
        // method, description: no match                                   -> 0
        // sum 300; coverage 1/1 -> +25 = 325; first token "github" -> +8 = 333
        // exact name: neither path nor method equals "github" -> no bonus
        assert_eq!(score_of("github", &[github()]), 333);
    }

    #[test]
    fn coverage_of_three_fifths_scores_310() {
        // Query "github create issue pull request": 5 tokens, 3 matched
        // (pull and request match nothing), no field contains the whole query.
        // path 3*48 = 144; connector 32; method 80; description 40 -> 296
        // coverage 3/5 = 0.6 is not < 0.6 -> passes; not 1 -> +round(6) = 6 -> 302
        // first token "github" -> +8 = 310; no exact-name bonus
        assert_eq!(
            score_of("github create issue pull request", &[github()]),
            310
        );
        // One more unmatched token: 3/6 = 0.5 < 0.6 and no exact phrase.
        assert!(scores("github create issue pull request now", &[github()]).is_empty());
    }

    #[test]
    fn prefix_token_scores_twice_the_weight() {
        // Query "crea": 1 token; "crea" is a prefix of the token "create".
        // path:        raw has it inside: phrase 12*6 = 72; token 12*2 = 24 -> 96
        // connector:   nothing ("github")                                    -> 0
        // method:      raw "create issue" starts with it 10*9 = 90; 10*2 -> 110
        // description: raw "create an issue" starts with it 5*9 = 45; 5*2 -> 55
        // sum 261; coverage 1 -> +25 = 286; first tokens github/create != crea
        assert_eq!(score_of("crea", &[github()]), 286);
    }

    #[test]
    fn substring_token_scores_once() {
        // Query "ssue": in no token as a prefix either way, only inside raw.
        // path: phrase 12*6 = 72 + 12 = 84; connector 0;
        // method: phrase 10*6 = 60 + 10 = 70; description 5*6 = 30 + 5 = 35
        // sum 189; coverage 1 -> +25 = 214; no first-token or name bonus
        assert_eq!(score_of("ssue", &[github()]), 214);
    }

    #[test]
    fn list_items_finds_only_list_items_with_513() {
        // path "items list items": phrase inside 72; list 48, items 48 -> 168
        // connector "items": list none; items 32 -> 32
        // method "list items" == query 140; list 40, items 40 -> 220
        // description "list all items": list 20, items 20 -> 40
        // sum 460; coverage 1 -> 485; method token[0] "list" -> +8; name +20
        assert_eq!(
            scores("list items", &[items()]),
            [("items.listItems".to_string(), 513)]
        );
        // createItem matches only "items": coverage 1/2 < 1, no exact phrase.
        assert_eq!(
            scores("LIST_ITEMS", &[items()]),
            [("items.listItems".to_string(), 513)]
        );
    }

    #[test]
    fn items_query_ranks_both_methods() {
        // listItems: path starts with it 108 + 48; connector == 112 + 32;
        // method phrase 60 + 40; description phrase 30 + 20 = 450
        // -> +25, first token "items" +8 = 483
        // createItem: path 108 + 48; connector 144; method "create item":
        // "items".startsWith("item") 10*2 = 20; description 5*2 = 10 = 330
        // -> +25, +8 = 363
        assert_eq!(
            scores("items", &[items()]),
            [
                ("items.listItems".to_string(), 483),
                ("items.createItem".to_string(), 363)
            ]
        );
    }

    #[test]
    fn two_of_three_tokens_matching_scores_247() {
        // "create item please": path 96, connector 16 ("items" starts with
        // "item"), method 80, description 40 = 232; 2/3 passes 0.6
        // -> +round(6.67) = 7 = 239; method token[0] "create" -> +8 = 247
        assert_eq!(
            scores("create item please", &[items()]),
            [("items.createItem".to_string(), 247)]
        );
    }

    #[test]
    fn a_repeated_query_word_never_reaches_full_coverage() {
        // "items items" has 2 tokens (needs coverage 1) but a set of 1 match.
        let found = search_connectors("items items", &[items()], None);
        assert!(found.results.is_empty());
        assert_eq!(found.total, 0);
        assert!(!found.truncated);
    }

    #[test]
    fn an_empty_or_separator_only_query_finds_nothing() {
        for query in ["", " ", "  \t\n", "___", "./:-", "\u{3000}"] {
            assert!(
                scores(query, &[items()]).is_empty(),
                "query {query:?} should find nothing"
            );
        }
    }

    #[test]
    fn snippets_rank_with_methods() {
        let repo = connector("repoApi", &[("getRepo", Some("Get a repository"))], &[]);
        let snippets = [Snippet {
            name: "my-snippet".to_string(),
            description: "Nightly report".to_string(),
            code: String::new(),
            saved_at: 0,
            input_schema: None,
            connectors: None,
        }];
        // getRepo: path 24 + connector 16 + method 20 ("report" starts with
        // "repo"; description has nothing) = 60, +25 = 85.
        // snippet: only the description matches: phrase 5*6 = 30 + 5*4 = 20
        // = 50, +25 = 75.
        let output = search_connectors("report", &[repo], Some(&snippets));
        let got: Vec<_> = output
            .results
            .iter()
            .map(|r| (r.path.as_str(), r.kind, r.score, r.connector.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("repoApi.getRepo", SearchKind::Method, 85, "repoApi"),
                ("my-snippet", SearchKind::Snippet, 75, "snippet"),
            ]
        );
        assert_eq!(output.results[1].requires_approval, None);
    }

    #[test]
    fn ties_are_broken_by_locale_compare_on_path() {
        // Same score for both; code point order would put "x.B" first.
        let tie = connector("x", &[("B", None), ("a", None)], &[]);
        let found = scores("x", &[tie]);
        assert_eq!(found[0].1, found[1].1);
        let paths: Vec<_> = found.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, ["x.a", "x.B"]);
    }

    #[test]
    fn equal_score_and_path_keep_input_order() {
        let first = connector("x", &[("m", Some("first"))], &[]);
        let second = connector("x", &[("m", Some("second"))], &[]);
        let output = search_connectors("x m", &[first, second], None);
        let descriptions: Vec<_> = output
            .results
            .iter()
            .map(|r| r.description.as_deref())
            .collect();
        assert_eq!(descriptions, [Some("first"), Some("second")]);
    }

    fn many(count: usize) -> ConnectorDescription {
        let names: Vec<String> = (0..count).map(|i| format!("tool{i:02}")).collect();
        let methods: Vec<(&str, Option<&str>)> = names.iter().map(|n| (n.as_str(), None)).collect();
        connector("c", &methods, &[])
    }

    #[test]
    fn results_are_truncated_at_fifty() {
        let output = search_connectors("tool", &[many(60)], None);
        assert_eq!(output.results.len(), 50);
        assert_eq!(output.total, 60);
        assert!(output.truncated);
        // Equal scores, so the path order decides: tool00 first.
        assert_eq!(output.results[0].path, "c.tool00");
        assert_eq!(output.results[49].path, "c.tool49");

        let exact = search_connectors("tool", &[many(50)], None);
        assert_eq!(
            (exact.results.len(), exact.total, exact.truncated),
            (50, 50, false)
        );
        let over = search_connectors("tool", &[many(51)], None);
        assert_eq!(
            (over.results.len(), over.total, over.truncated),
            (50, 51, true)
        );
    }

    #[test]
    fn requires_approval_is_set_only_when_true() {
        let desc = connector(
            "x",
            &[("a", None), ("b", None), ("c", None), ("d", None)],
            &[
                ("a", approval()),
                (
                    "b",
                    ToolAnnotations {
                        requires_approval: Some(false),
                        replay: None,
                    },
                ),
                (
                    "c",
                    ToolAnnotations {
                        requires_approval: None,
                        replay: Some(Replay::Reexecute),
                    },
                ),
            ],
        );
        let output = search_connectors("x", &[desc], None);
        let flags: Vec<_> = output
            .results
            .iter()
            .map(|r| (r.method.as_str(), r.requires_approval))
            .collect();
        assert_eq!(
            flags,
            [("a", Some(true)), ("b", None), ("c", None), ("d", None)]
        );
        let value = serde_json::to_value(&output.results[1]).unwrap();
        assert!(value.get("requiresApproval").is_none());
    }

    #[test]
    fn nothing_matches_zzz() {
        assert!(scores("zzz", &[items(), github()]).is_empty());
    }

    mod normalize {
        use super::super::*;

        #[test]
        fn splits_camel_case_without_overlapping_matches() {
            assert_eq!(normalize_search_text("aBC"), "a bc");
            assert_eq!(normalize_search_text("aBcD"), "a bc d");
            assert_eq!(normalize_search_text("a1B2C"), "a1 b2 c");
            assert_eq!(normalize_search_text("userId2Name"), "user id2 name");
            // The raw split, before lower-casing.
            assert_eq!(split_camel_case("aBC"), "a BC");
            assert_eq!(split_camel_case("aBcD"), "a Bc D");
            assert_eq!(split_camel_case("a1B2C"), "a1 B2 C");
            assert_eq!(split_camel_case("userId2Name"), "user Id2 Name");
        }

        #[test]
        fn collapses_separator_runs_to_one_space() {
            assert_eq!(normalize_search_text("a__b"), "a b");
            assert_eq!(normalize_search_text("a._/:-b"), "a b");
            assert_eq!(normalize_search_text("_a_"), "a");
            assert_eq!(normalize_search_text("  A  "), "a");
        }

        #[test]
        fn tokens_are_runs_of_ascii_letters_and_digits() {
            assert_eq!(tokenize("getRepo-v2"), ["get", "repo", "v2"]);
            assert_eq!(tokenize("a b"), ["a", "b"]);
            // A non-ASCII letter is a separator, but stays in the raw text.
            assert_eq!(tokenize("caf\u{e9}s"), ["caf", "s"]);
            assert_eq!(normalize_search_text("Caf\u{c9}"), "caf\u{e9}");
            assert!(tokenize("___").is_empty());
        }
    }
}
