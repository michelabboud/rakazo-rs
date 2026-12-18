//! Which provider servers the deployment names for a
//! person (ORG-25 O1/O2): `RAKAZO_CREDENTIAL_PROVIDER_ORIGINS`,
//! read once at start by API and worker. Entries are
//! comma- or whitespace-separated: `<origin>` (everyone
//! here may connect it) or `<origin>@<user>+<user>`
//! (only those people).

use rakazo_auth::provider_protocol::canonical_provider_origin;

/// The environment setting's entries allowed for this
/// person, in order, each once. An unreadable entry is
/// skipped with one warning that never carries its text.
pub fn origins_for(user_id: &str, setting: &str) -> Vec<String> {
    let mut origins: Vec<String> = Vec::new();
    for entry in setting.split(|c: char| c.is_whitespace() || c == ',').filter(|e| !e.is_empty()) {
        // The `@` counts only after the `://` part (O1).
        let at = entry.rfind('@');
        let scheme_end = entry.find("://").map(|i| i + 2);
        let bound = at.is_some_and(|at| Some(at) > scheme_end);
        let origin_text = if bound {
            &entry[..at.unwrap()]
        } else {
            entry
        };
        let Some(origin) = canonical_provider_origin(origin_text) else {
            tracing::warn!("credential provider origin ignored");
            continue;
        };
        if bound
            && !entry[at.unwrap() + 1..]
                .split('+')
                .any(|bound_user| bound_user == user_id)
        {
            continue;
        }
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    origins
}

/// The setting as the process environment carries it,
/// read once by the caller at start.
pub fn origins_setting_from_env() -> String {
    std::env::var("RAKAZO_CREDENTIAL_PROVIDER_ORIGINS").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_table() {
        // Two separators, bound entry, port kept, upper-case host folded.
        let setting = "https://one.example.com, https://TWO.example.com:8443@alice+bob  http://127.0.0.1:9";
        assert_eq!(
            origins_for("alice", setting),
            vec![
                "https://one.example.com".to_string(),
                "https://two.example.com:8443".to_string(),
                "http://127.0.0.1:9".to_string()
            ]
        );
        assert_eq!(
            origins_for("carol", setting),
            vec![
                "https://one.example.com".to_string(),
                "http://127.0.0.1:9".to_string()
            ]
        );
        // A path, a password or a query makes the entry unreadable.
        assert!(origins_for("alice", "https://a.example.com/p").is_empty());
        assert!(origins_for("alice", "https://u:p@a.example.com").is_empty());
        assert!(origins_for("alice", "https://a.example.com/?x=1").is_empty());
        // Duplicates collapse; order kept.
        assert_eq!(
            origins_for("alice", "https://a.example.com https://a.example.com"),
            vec!["https://a.example.com".to_string()]
        );
        // An `@` after the scheme binds the entry to the named people.
        assert_eq!(
            origins_for("alice", "https://a.example.com@alice"),
            vec!["https://a.example.com".to_string()]
        );
        assert!(origins_for("mallory", "https://a.example.com@alice").is_empty());
        assert!(origins_for("alice", "").is_empty());
    }
}
