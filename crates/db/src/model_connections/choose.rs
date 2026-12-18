//! Choosing which of a member's connections serves a model (H1, H2):
//! a preference naming the model wins, then the newest preference for
//! the provider, then the newest credential. Unreadable secrets are
//! not skipped. Orders are the TS credential orders exactly.

use rakazo_contracts::model_secret::usable_model_id;
use rakazo_contracts::models::{canonical_pi_provider_id, stored_pi_provider_ids};

/// A connection row the choice reads.
pub trait OrderedCredential {
    fn credential_id(&self) -> &str;
    fn credential_provider(&self) -> &str;
    fn credential_updated_ms(&self) -> i64;
    fn credential_created_ms(&self) -> i64;
}

/// The provider filter VALUES for a provider id (D3): the single id,
/// or every stored id that canonicalizes to it.
pub fn provider_filter_ids(provider: &str) -> Vec<String> {
    stored_pi_provider_ids(provider)
}

fn compare_desc_id(left: &str, right: &str) -> std::cmp::Ordering {
    right.cmp(left)
}

/// Newest-first order (updatedAt desc, createdAt desc, id desc).
pub fn newest_first<T: OrderedCredential>(rows: &mut [T]) {
    rows.sort_by(|left, right| {
        right
            .credential_updated_ms()
            .cmp(&left.credential_updated_ms())
            .then_with(|| right.credential_created_ms().cmp(&left.credential_created_ms()))
            .then_with(|| compare_desc_id(left.credential_id(), right.credential_id()))
    });
}

/// A saved preference with its credential.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderedPreference<'a, T: OrderedCredential> {
    pub credential: &'a T,
    pub model_id: Option<String>,
    pub updated_ms: i64,
}

fn compare_preferences<T: OrderedCredential>(
    left: &OrderedPreference<'_, T>,
    right: &OrderedPreference<'_, T>,
) -> std::cmp::Ordering {
    right
        .updated_ms
        .cmp(&left.updated_ms)
        .then_with(|| compare_desc_id(left.credential.credential_id(), right.credential.credential_id()))
}

/// The choice result: a preference won, or a bare credential.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelChoice<'a, T: OrderedCredential> {
    Preference(&'a OrderedPreference<'a, T>),
    Credential(&'a T),
}

/// The credential a save or run would use for this provider and model.
pub fn choose_model_credential<'a, T: OrderedCredential>(
    provider: &str,
    model_id: Option<&str>,
    preferences: &'a [OrderedPreference<'a, T>],
    credentials: &'a [T],
) -> Option<ModelChoice<'a, T>> {
    let requested = model_id.and_then(usable_model_id);
    let mut prefs: Vec<&OrderedPreference<'a, T>> = preferences
        .iter()
        .filter(|preference| {
            canonical_pi_provider_id(preference.credential.credential_provider())
                == canonical_pi_provider_id(provider)
        })
        .collect();
    prefs.sort_by(|left, right| compare_preferences(left, right));
    if let Some(requested) = &requested
        && let Some(matching) = prefs
            .iter()
            .find(|preference| preference.model_id.as_deref() == Some(requested.as_str()))
    {
        return Some(ModelChoice::Preference(matching));
    }
    if let Some(first) = prefs.first() {
        return Some(ModelChoice::Preference(first));
    }
    let mut candidates: Vec<&T> = credentials
        .iter()
        .filter(|item| {
            canonical_pi_provider_id(item.credential_provider()) == canonical_pi_provider_id(provider)
        })
        .collect();
    candidates.sort_by(|left, right| {
        right
            .credential_updated_ms()
            .cmp(&left.credential_updated_ms())
            .then_with(|| right.credential_created_ms().cmp(&left.credential_created_ms()))
            .then_with(|| compare_desc_id(left.credential_id(), right.credential_id()))
    });
    candidates
        .first()
        .map(|credential| ModelChoice::Credential(*credential))
}

/// Credentials to try when saving a main model, best first: the
/// preference owning the model alone, else the latest preference
/// ahead of older credentials, then the rest newest first.
pub fn default_model_credential_candidates<'a, T: OrderedCredential>(
    provider: &str,
    model_id: Option<&str>,
    preferences: &'a [OrderedPreference<'a, T>],
    credentials: &'a [T],
) -> Vec<&'a T> {
    let requested = model_id.and_then(usable_model_id);
    let mut prefs: Vec<&OrderedPreference<'a, T>> = preferences
        .iter()
        .filter(|preference| {
            canonical_pi_provider_id(preference.credential.credential_provider())
                == canonical_pi_provider_id(provider)
        })
        .collect();
    prefs.sort_by(|left, right| compare_preferences(left, right));

    let mut target: Vec<&T> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut append = |target: &mut Vec<&'a T>, credential: &'a T| {
        if !seen.contains(&credential.credential_id()) {
            seen.push(credential.credential_id());
            target.push(credential);
        }
    };
    if let Some(requested) = &requested
        && let Some(owner) = prefs
            .iter()
            .find(|preference| preference.model_id.as_deref() == Some(requested.as_str()))
    {
        append(&mut target, owner.credential);
        return target;
    }
    if let Some(first) = prefs.first() {
        append(&mut target, first.credential);
    }
    let mut rest: Vec<&T> = credentials
        .iter()
        .filter(|item| {
            canonical_pi_provider_id(item.credential_provider()) == canonical_pi_provider_id(provider)
        })
        .collect();
    rest.sort_by(|left, right| {
        right
            .credential_updated_ms()
            .cmp(&left.credential_updated_ms())
            .then_with(|| right.credential_created_ms().cmp(&left.credential_created_ms()))
            .then_with(|| compare_desc_id(left.credential_id(), right.credential_id()))
    });
    for credential in rest {
        append(&mut target, credential);
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    struct Row {
        id: &'static str,
        provider: &'static str,
        updated: i64,
        created: i64,
    }

    impl OrderedCredential for Row {
        fn credential_id(&self) -> &str {
            self.id
        }
        fn credential_provider(&self) -> &str {
            self.provider
        }
        fn credential_updated_ms(&self) -> i64 {
            self.updated
        }
        fn credential_created_ms(&self) -> i64 {
            self.created
        }
    }

    fn row(id: &'static str, provider: &'static str, updated: i64, created: i64) -> Row {
        Row {
            id,
            provider,
            updated,
            created,
        }
    }

    fn pref<'a>(credential: &'a Row, model_id: Option<&str>, updated_ms: i64) -> OrderedPreference<'a, Row> {
        OrderedPreference {
            credential,
            model_id: model_id.map(str::to_owned),
            updated_ms,
        }
    }

    #[test]
    fn preference_naming_the_model_wins_over_newer_preference() {
        let c1 = row("c1", "openai", 10, 5);
        let c2 = row("c2", "openai", 20, 5);
        let creds = vec![c1.clone(), c2.clone()];
        let prefs = vec![
            pref(&creds[1], Some("gpt-5.5"), 100),
            pref(&creds[0], Some("gpt-4o"), 50),
        ];
        let choice = choose_model_credential("openai", Some("gpt-4o"), &prefs, &creds);
        match choice {
            Some(ModelChoice::Preference(p)) => {
                assert_eq!(p.credential.id, "c1");
                assert_eq!(p.model_id.as_deref(), Some("gpt-4o"));
            }
            other => panic!("expected preference win, got {other:?}"),
        }
    }

    #[test]
    fn newest_preference_wins_when_none_names_the_model() {
        let c1 = row("c1", "openai", 10, 5);
        let c2 = row("c2", "openai", 20, 5);
        let creds = vec![c1, c2];
        let prefs = vec![
            pref(&creds[1], Some("gpt-5.5"), 100),
            pref(&creds[0], Some("gpt-4o"), 50),
        ];
        match choose_model_credential("openai", Some("gpt-9"), &prefs, &creds) {
            Some(ModelChoice::Preference(p)) => assert_eq!(p.credential.id, "c2"),
            other => panic!("expected newest preference, got {other:?}"),
        }
        // A blank requested model also takes the newest preference.
        match choose_model_credential("openai", Some("  "), &prefs, &creds) {
            Some(ModelChoice::Preference(p)) => assert_eq!(p.credential.id, "c2"),
            other => panic!("expected newest preference, got {other:?}"),
        }
    }

    #[test]
    fn newest_credential_when_no_preference_for_provider() {
        let c1 = row("c1", "openai", 10, 9);
        let c2 = row("c2", "openai", 10, 9);
        let c3 = row("c3", "anthropic", 999, 9);
        let creds = vec![c1, c2, c3];
        let prefs = vec![pref(&creds[2], Some("claude"), 500)];
        match choose_model_credential("openai", Some("gpt-5.5"), &prefs, &creds) {
            Some(ModelChoice::Credential(c)) => assert_eq!(c.id, "c2"),
            other => panic!("expected newest credential by id tiebreak, got {other:?}"),
        }
        assert_eq!(choose_model_credential("google", None, &prefs, &creds), None);
    }

    #[test]
    fn candidates_owner_of_model_stands_alone() {
        let c1 = row("c1", "openai", 10, 5);
        let c2 = row("c2", "openai", 20, 5);
        let creds = vec![c1, c2];
        let prefs = vec![
            pref(&creds[1], Some("gpt-5.5"), 999),
            pref(&creds[0], Some("gpt-4o"), 1),
        ];
        let got = default_model_credential_candidates("openai", Some("gpt-4o"), &prefs, &creds);
        let ids: Vec<&str> = got.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["c1"]);
    }

    #[test]
    fn candidates_latest_preference_then_newest_rest() {
        let c1 = row("c1", "openai", 10, 5);
        let c2 = row("c2", "openai", 20, 5);
        let c3 = row("c3", "openai", 30, 5);
        let creds = vec![c1, c2, c3];
        let prefs = vec![pref(&creds[1], Some("gpt-5.5"), 5)];
        let got = default_model_credential_candidates("openai", Some("gpt-9"), &prefs, &creds);
        let ids: Vec<&str> = got.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["c2", "c3", "c1"]);
    }

    #[test]
    fn newest_first_orders_by_updated_created_id() {
        let mut rows = vec![
            row("b", "openai", 10, 5),
            row("a", "openai", 20, 1),
            row("c", "openai", 10, 9),
            row("d", "openai", 10, 9),
        ];
        newest_first(&mut rows);
        let ids: Vec<&str> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["a", "d", "c", "b"]);
    }
}
