//! Route matching shared by the compiler's navigate checks and `expects` derivation.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::sexpr::SExpression;

/// The path part of a concrete path or a pattern: a concrete path's query and fragment, and a pattern's
/// declared query names (`/callback?code&state`), never take part in matching.
fn path_part(text: &str) -> &str {
    text.split(['?', '#']).next().unwrap_or("")
}

/// The query names a pattern declares after `?`, joined by `&` (EXEC-ENDPOINT-7).
fn declared_query_names(pattern: &str) -> impl Iterator<Item = &str> {
    pattern.split_once('?').map_or("", |(_, names)| names).split('&').filter(|name| !name.is_empty())
}

/// A concrete path matches a pattern when the segment counts agree and every pattern
/// segment is either a `:param` or the same literal.
pub fn path_matches_pattern(path: &str, pattern: &str) -> bool {
    let path_parts: Vec<&str> = path_part(path).split('/').filter(|s| !s.is_empty()).collect();
    let pattern_parts: Vec<&str> = path_part(pattern).split('/').filter(|s| !s.is_empty()).collect();
    if path_parts.len() != pattern_parts.len() {
        return false;
    }
    path_parts
        .iter()
        .zip(pattern_parts.iter())
        .all(|(path_part, pattern_part)| pattern_part.starts_with(':') || path_part == pattern_part)
}

/// Orders two patterns most-specific-first (EXEC-ENDPOINT-3): at the first segment where they disagree in
/// kind, a literal outranks a `:param`; patterns that agree in kind everywhere are `Equal`.
pub fn compare_path_specificity(a: &str, b: &str) -> core::cmp::Ordering {
    let a_parts = path_part(a).split('/').filter(|s| !s.is_empty());
    let b_parts = path_part(b).split('/').filter(|s| !s.is_empty());
    for (a_part, b_part) in a_parts.zip(b_parts) {
        let (a_param, b_param) = (a_part.starts_with(':'), b_part.starts_with(':'));
        if a_param != b_param {
            return if a_param { core::cmp::Ordering::Greater } else { core::cmp::Ordering::Less };
        }
    }
    core::cmp::Ordering::Equal
}

/// The pattern a concrete path resolves to among `patterns`: the most specific match, the first declared on a tie.
pub fn best_path_match<'a>(path: &str, patterns: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut best: Option<&'a str> = None;
    for pattern in patterns {
        if !path_matches_pattern(path, pattern) {
            continue;
        }
        if best.is_none_or(|held| compare_path_specificity(pattern, held) == core::cmp::Ordering::Less) {
            best = Some(pattern);
        }
    }
    best
}

/// The declared patterns that match a strict, non-empty prefix of `path`, shallowest first (the nav-stack cold-load
/// seed, EXEC-ENDPOINT-3): for each prefix, the pattern `best_path_match` picks, paired with the concrete prefix.
/// A query or fragment is ignored; the root is not an ancestor entry.
pub fn ancestor_matches<'a>(path: &str, patterns: &[&'a str]) -> Vec<(String, &'a str)> {
    let clean = path.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    (1..segments.len())
        .filter_map(|depth| {
            let prefix = format!("/{}", segments[..depth].join("/"));
            best_path_match(&prefix, patterns.iter().copied()).map(|pattern| (prefix, pattern))
        })
        .collect()
}

/// The value an address spells as `raw`; text that is no valid encoding is its own value.
fn decoded(raw: &str) -> String {
    crate::codec::decode_uri_component(raw).unwrap_or_else(|_| raw.to_string())
}

/// The percent-decoded `:param` values `path` gives `pattern`, by name (none when it does not match), and the value of each query
/// name the pattern declares (EXEC-ENDPOINT-7): percent-decoded, empty text when the query lacks it; a query key the
/// pattern does not declare, and the fragment, never reach the page.
pub fn route_params(pattern: &str, path: &str) -> Option<crate::value::ValueMap> {
    let route: Vec<&str> = path_part(pattern).trim_matches('/').split('/').collect();
    let actual: Vec<&str> = path_part(path).trim_matches('/').split('/').collect();
    if route.len() != actual.len() {
        return None;
    }
    let mut params = crate::value::ValueMap::default();
    for (r, a) in route.iter().zip(&actual) {
        match r.strip_prefix(':') {
            Some(_) if a.is_empty() => return None,
            Some(name) => {
                params.insert(name.to_string().into(), crate::value::Value::string(decoded(a)));
            }
            None if r == a => {}
            None => return None,
        }
    }
    let query = path.split('#').next().unwrap_or("").split_once('?').map_or("", |(_, q)| q);
    for name in declared_query_names(pattern) {
        let raw = query
            .split('&')
            .find_map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (crate::codec::decode_uri_component(key).as_deref().unwrap_or(key) == name).then_some(value)
            })
            .unwrap_or("");
        params.insert(name.to_string().into(), crate::value::Value::string(decoded(raw)));
    }
    Some(params)
}

/// The static prefix of a dynamic navigate target: `(str/concat "/inspection/" @entity.id)`
/// gives `/inspection/`. Anything else is runtime-resolved.
pub fn extract_static_path_prefix(expr: &SExpression) -> Option<String> {
    let SExpression::Array(arr) = expr else {
        return None;
    };
    match (arr.first(), arr.get(1)) {
        (Some(SExpression::String(op)), Some(SExpression::String(first))) if op == "str/concat" => {
            Some(first.clone().into_inner())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cmp::Ordering;

    #[test]
    fn a_param_takes_no_value_from_an_empty_segment() {
        assert!(route_params("/:slug", "/").is_none());
        assert!(route_params("/:slug?tab", "/?tab=1").is_none());
    }

    #[test]
    fn control_a_param_takes_the_segment_the_path_has() {
        let params = route_params("/:slug", "/a").expect("matches");
        assert_eq!(params.get("slug").and_then(|v| v.as_str()), Some("a"));
        assert!(route_params("/", "/").is_some());
    }

    #[test]
    fn route_precedence_literal_beats_param_at_the_first_disagreeing_segment() {
        assert_eq!(compare_path_specificity("/notes/tree", "/notes/:id"), Ordering::Less);
        assert_eq!(compare_path_specificity("/notes/:id", "/notes/tree"), Ordering::Greater);
        assert_eq!(compare_path_specificity("/x/:a/y", "/:b/c/y"), Ordering::Less);
        assert_eq!(compare_path_specificity("/notes/:id", "/orders/:id"), Ordering::Equal);
    }

    #[test]
    fn route_precedence_best_match_ignores_declaration_order_except_on_ties() {
        let declared = ["/notes/:id", "/notes/tree", "/notes"];
        assert_eq!(best_path_match("/notes/tree", declared), Some("/notes/tree"));
        assert_eq!(best_path_match("/notes/n-4", declared), Some("/notes/:id"));
        assert_eq!(best_path_match("/notes", declared), Some("/notes"));
        assert_eq!(best_path_match("/other", declared), None);
        assert_eq!(best_path_match("/a/b", ["/a/:x", "/a/:y"]), Some("/a/:x"));
    }

    #[test]
    fn route_precedence_best_match_ignores_a_query_or_fragment() {
        let declared = ["/items/:id", "/items/new"];
        assert_eq!(best_path_match("/items/new?x=1", declared), Some("/items/new"));
        assert_eq!(best_path_match("/items/7#top", declared), Some("/items/:id"));
        assert!(path_matches_pattern("/items/7?x=1", "/items/:id"));
        assert!(!path_matches_pattern("/items?x=1/7", "/items/:id"));
    }

    #[test]
    fn ancestors_are_the_declared_pages_matching_each_strict_prefix_shallowest_first() {
        let declared = ["/", "/docs", "/docs/:id", "/docs/:id/edit"];
        assert_eq!(
            ancestor_matches("/docs/7/edit", &declared),
            vec![("/docs".to_string(), "/docs"), ("/docs/7".to_string(), "/docs/:id")]
        );
        assert_eq!(ancestor_matches("/docs/7?tab=1#x", &declared), vec![("/docs".to_string(), "/docs")]);
    }

    #[test]
    fn ancestors_skip_a_prefix_no_page_declares_and_literal_beats_param() {
        assert_eq!(ancestor_matches("/a/b/c", &["/a/:x", "/a/b"]), vec![("/a/b".to_string(), "/a/b")]);
        assert_eq!(ancestor_matches("/a/b", &["/a/b"]), Vec::<(String, &str)>::new());
    }

    #[test]
    fn ancestors_control_a_root_or_single_segment_path_has_none() {
        assert!(ancestor_matches("/", &["/", "/docs"]).is_empty());
        assert!(ancestor_matches("/docs", &["/", "/docs"]).is_empty());
    }

    // EXEC-ENDPOINT-3: a param is the value, not its spelling in the address.
    #[test]
    fn a_param_is_the_decoded_segment_once() {
        let id = |path: &str| route_params("/tasks/:id", path).and_then(|params| params.get("id").and_then(|v| v.as_str()).map(str::to_string));
        assert_eq!(id("/tasks/Task%20Id%201").as_deref(), Some("Task Id 1"));
        assert_eq!(id("/tasks/50%2525").as_deref(), Some("50%25"), "decoded once");
        assert_eq!(id("/tasks/a%2Fb").as_deref(), Some("a/b"), "an encoded slash splits no segment");
        assert_eq!(id("/tasks/100%").as_deref(), Some("100%"), "text that is no encoding stays as it is");
    }

    // EXEC-ENDPOINT-7: a declared query name reaches the page; an undeclared key never does.
    #[test]
    fn a_pattern_declaring_query_names_matches_the_path_and_delivers_their_values() {
        let pattern = "/connect/callback?code&state";
        assert!(path_matches_pattern("/connect/callback?code=4%2F0Ab&state=s1", pattern));
        let params = route_params(pattern, "/connect/callback?state=s1&code=4%2F0Ab&scope=x").expect("matches");
        assert_eq!(params.get("code").and_then(|v| v.as_str()), Some("4/0Ab"));
        assert_eq!(params.get("state").and_then(|v| v.as_str()), Some("s1"));
        assert!(params.get("scope").is_none());
    }

    #[test]
    fn control_a_pattern_without_a_query_declaration_delivers_no_query_value() {
        let params = route_params("/connect/callback", "/connect/callback?code=1").expect("matches");
        assert!(params.get("code").is_none());
        assert!(path_matches_pattern("/connect/callback?code=1", "/connect/callback"));
    }

    #[test]
    fn edge_a_declared_name_absent_from_the_query_is_empty_text_and_path_params_still_bind() {
        let params = route_params("/w/:person?tab", "/w/ana#top").expect("matches");
        assert_eq!(params.get("person").and_then(|v| v.as_str()), Some("ana"));
        assert_eq!(params.get("tab").and_then(|v| v.as_str()), Some(""));
        assert_eq!(best_path_match("/w/ana?tab=2", ["/w/:person?tab", "/w/list"]), Some("/w/:person?tab"));
        assert_eq!(compare_path_specificity("/w/list?tab", "/w/:person"), Ordering::Less);
    }

    #[test]
    fn edge_an_undecodable_query_value_is_kept_as_written() {
        let params = route_params("/c?code", "/c?code=%E0%A4").expect("matches");
        assert_eq!(params.get("code").and_then(|v| v.as_str()), Some("%E0%A4"));
    }
}
