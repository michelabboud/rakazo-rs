//! Experiment split and event tagging (ACC-9 E1-E3).
//! TS sources: packages/contracts/src/experiments.ts,
//! packages/adapters/src/analytics/experiments.ts.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

/// `signup-survey-order` variants; the first is the control.
pub const SIGNUP_SURVEY_ORDER: &[&str] = &["payment-first", "survey-first"];
/// `onboarding-walkthrough` variants; the first is the control.
pub const ONBOARDING_WALKTHROUGH: &[&str] = &["classic", "walkthrough"];

const CATALOG: &[(&str, &[&str])] = &[
    ("signup-survey-order", SIGNUP_SURVEY_ORDER),
    ("onboarding-walkthrough", ONBOARDING_WALKTHROUGH),
];

fn catalog_variants(key: &str) -> Option<&'static [&'static str]> {
    CATALOG
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, v)| *v)
}

/// Events judged on either experiment's outcome (E2).
const JUDGED_EVENTS: &[&str] = &[
    "account_created",
    "screen_viewed",
    "signup_survey_answered",
    "checkout_opened",
    "subscription_started",
    "subscription_first_paid",
    "run_completed",
];

/// The running set from the deployment's `EXPERIMENTS` setting:
/// comma-separated keys, trimmed, unknown ones ignored (E1).
#[derive(Clone, Debug, Default)]
pub struct Experiments {
    live: HashSet<&'static str>,
}

impl Experiments {
    pub fn from_running_keys(running: Option<&str>) -> Self {
        let live = running
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter_map(|key| {
                CATALOG
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(name, _)| *name)
            })
            .collect();
        Self { live }
    }

    /// From the process `EXPERIMENTS` variable.
    pub fn from_env() -> Self {
        Self::from_running_keys(std::env::var("EXPERIMENTS").ok().as_deref())
    }

    pub fn running(&self, key: &str) -> bool {
        self.live.contains(key)
    }

    /// The subject's variant; always the control unless running.
    /// An unknown key answers the empty string.
    pub fn variant(&self, key: &str, subject_id: &str) -> &'static str {
        let Some(variants) = catalog_variants(key) else {
            return "";
        };
        if !self.live.contains(key) {
            return variants[0];
        }
        let digest = Sha256::digest(format!("{key}:{subject_id}").as_bytes());
        variants[usize::from(digest[0]) % variants.len()]
    }

    /// What to pass when capturing an event the test is judged on;
    /// nothing unless it is running.
    pub fn tags(&self, key: &str, subject_id: &str) -> Option<Vec<(String, String)>> {
        self.live
            .contains(key)
            .then(|| vec![(key.to_owned(), self.variant(key, subject_id).to_owned())])
    }

    /// E2's tags for one capture: both experiments tag their judged
    /// events, except `account_created` under signup-survey-order,
    /// which only counts from the web or desktop surface.
    pub fn tags_for_event(
        &self,
        event_name: &str,
        surface: Option<&str>,
        subject_id: &str,
    ) -> Vec<(String, String)> {
        if !JUDGED_EVENTS.contains(&event_name) {
            return Vec::new();
        }
        let mut tags = Vec::new();
        if self.running("signup-survey-order") {
            let eligible_signup =
                event_name != "account_created" || matches!(surface, Some("web" | "desktop"));
            if eligible_signup {
                tags.extend(
                    self.tags("signup-survey-order", subject_id)
                        .unwrap_or_default(),
                );
            }
        }
        if self.running("onboarding-walkthrough") {
            tags.extend(
                self.tags("onboarding-walkthrough", subject_id)
                    .unwrap_or_default(),
            );
        }
        tags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_unless_running() {
        for running in [None, Some(""), Some("unknown-test")] {
            let experiments = Experiments::from_running_keys(running);
            assert_eq!(
                experiments.variant("signup-survey-order", "org-1"),
                "payment-first"
            );
            assert_eq!(experiments.tags("signup-survey-order", "org-1"), None);
            assert!(!experiments.running("signup-survey-order"));
        }
    }

    #[test]
    fn stable_split() {
        let experiments = Experiments::from_running_keys(Some("other, signup-survey-order"));
        let ids: Vec<String> = (0..2000).map(|i| format!("org-{i}")).collect();
        let variants: Vec<&str> = ids
            .iter()
            .map(|id| experiments.variant("signup-survey-order", id))
            .collect();
        let again: Vec<&str> = ids
            .iter()
            .map(|id| experiments.variant("signup-survey-order", id))
            .collect();
        assert_eq!(variants, again, "same subject, same variant");
        let treated = variants.iter().filter(|v| **v == "survey-first").count();
        assert!(
            (900..1100).contains(&treated),
            "split about evenly: {treated}"
        );
        assert_eq!(
            experiments.tags("signup-survey-order", "org-1"),
            Some(vec![(
                "signup-survey-order".to_owned(),
                experiments
                    .variant("signup-survey-order", "org-1")
                    .to_owned()
            )])
        );
    }

    #[test]
    fn fixture_twenty_subjects() {
        // Computed independently (sha256 first byte % 2 over
        // "signup-survey-order:<subject>"), 10/10 split.
        let expected = [
            "survey-first",
            "survey-first",
            "payment-first",
            "survey-first",
            "survey-first",
            "payment-first",
            "payment-first",
            "payment-first",
            "survey-first",
            "payment-first",
            "survey-first",
            "survey-first",
            "survey-first",
            "payment-first",
            "payment-first",
            "payment-first",
            "survey-first",
            "survey-first",
            "payment-first",
            "payment-first",
        ];
        let experiments = Experiments::from_running_keys(Some("signup-survey-order"));
        for (index, want) in expected.iter().enumerate() {
            let subject = format!("subject-{}", index + 1);
            assert_eq!(
                experiments.variant("signup-survey-order", &subject),
                *want,
                "{subject}"
            );
        }
    }

    #[test]
    fn judged_event_tags() {
        let experiments = Experiments::from_running_keys(Some("signup-survey-order"));
        // account_created only from web/desktop surfaces.
        assert!(
            experiments
                .tags_for_event("account_created", Some("ios"), "user-1")
                .is_empty()
        );
        assert_eq!(
            experiments
                .tags_for_event("account_created", Some("web"), "user-1")
                .len(),
            1
        );
        assert_eq!(
            experiments
                .tags_for_event("run_completed", None, "user-1")
                .len(),
            1
        );
        assert!(
            experiments
                .tags_for_event("signed_in", None, "user-1")
                .is_empty()
        );
        let none = Experiments::from_running_keys(None);
        assert!(
            none.tags_for_event("screen_viewed", Some("web"), "user-1")
                .is_empty()
        );
    }
}
