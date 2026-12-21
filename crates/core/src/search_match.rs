//! Literal search matching (MSG-18 step 1): TS
//! `matchesSearchQuery` and `escapeSearchWildcards`
//! from `packages/core/src/primitives/search.ts`.

/// Whether any field contains the trimmed query,
/// case-insensitively. An empty query matches nothing.
pub fn matches_search_query(query: &str, fields: &[&str]) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    fields
        .iter()
        .any(|field| field.to_lowercase().contains(&needle))
}

/// Escape the SQL `LIKE` wildcards `\`, `%` and `_` with
/// a backslash, for use with `ESCAPE '\'`.
pub fn escape_search_wildcards(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_matches_nothing() {
        assert!(!matches_search_query("", &["x"]));
        assert!(!matches_search_query("   ", &["x"]));
        assert!(!matches_search_query("x", &[]));
    }

    #[test]
    fn case_insensitive_contains_any_field() {
        assert!(matches_search_query("Ann", &["ann@x.test"]));
        assert!(matches_search_query("ann", &["Bob", "ANN"]));
        assert!(matches_search_query("  ann  ", &["xannx"]));
        assert!(!matches_search_query("ann", &["Bob", "Cat"]));
    }

    #[test]
    fn wildcards_escape_literally() {
        assert_eq!(escape_search_wildcards("100%"), "100\\%");
        assert_eq!(escape_search_wildcards("a_b"), "a\\_b");
        assert_eq!(escape_search_wildcards("a\\b"), "a\\\\b");
        assert_eq!(escape_search_wildcards("plain"), "plain");
        assert_eq!(escape_search_wildcards(""), "");
    }
}
