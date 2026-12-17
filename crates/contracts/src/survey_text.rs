//! Signup-survey analytics text (ACC-9 V4): email addresses are
//! redacted before anything leaves the server; the stored row keeps
//! the original text.
//! TS source: packages/contracts/src/account/signup-survey.ts:63-107.

/// TS `SIGNUP_SURVEY_REASON_MAX`.
pub const SIGNUP_SURVEY_REASON_MAX: usize = 2000;
/// TS `SIGNUP_SURVEY_SOURCE_MAX`.
pub const SIGNUP_SURVEY_SOURCE_MAX: usize = 500;

/// Email-class characters (the TS run `[\p{L}\p{N}._%+@-]`): letters
/// and numbers plus `._%+@-`.
fn is_email_run_char(c: char) -> bool {
    c.is_alphabetic() || c.is_numeric() || matches!(c, '.' | '_' | '%' | '+' | '@' | '-')
}

/// The TS `EMAIL_TOKEN` test on one run's core (trailing dots aside).
fn is_email_core(core: &str) -> bool {
    let Some((local, domain)) = core.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || !local.chars().all(|c| {
            c.is_alphabetic() || c.is_numeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
        })
    {
        return false;
    }
    if domain.is_empty() || domain.contains('@') {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    // Every label but the last: letters, numbers, hyphens, non-empty.
    for label in &labels[..labels.len() - 1] {
        if label.is_empty()
            || !label
                .chars()
                .all(|c| c.is_alphabetic() || c.is_numeric() || c == '-')
        {
            return false;
        }
    }
    // The last label: at least two letters.
    let tld = labels[labels.len() - 1];
    tld.chars().count() >= 2 && tld.chars().all(|c| c.is_alphabetic())
}

fn redact_email_part(part: &str) -> String {
    if !part.contains('@') {
        return part.to_owned();
    }
    let trimmed_len = part.trim_end_matches('.').len();
    let (core, dots) = part.split_at(trimmed_len);
    if is_email_core(core) {
        format!("[redacted-email]{dots}")
    } else {
        part.to_owned()
    }
}

/// The first `units` UTF-16 code units (JS `slice(0, units)`); a lone
/// surrogate at the cut becomes U+FFFD.
fn slice_utf16_units(value: &str, units: usize) -> String {
    let taken: Vec<u16> = value.encode_utf16().take(units).collect();
    String::from_utf16_lossy(&taken)
}

fn sanitize(value: Option<&str>, max_length: usize) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut run = String::new();
    for c in trimmed.chars() {
        if is_email_run_char(c) {
            run.push(c);
        } else {
            out.push_str(&redact_email_part(&run));
            run.clear();
            out.push(c);
        }
    }
    out.push_str(&redact_email_part(&run));
    Some(slice_utf16_units(&out, max_length))
}

/// The redacted event texts (V4): `reason` and `surveySource`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurveyAnalyticsText {
    pub reason: Option<String>,
    pub survey_source: Option<String>,
}

/// TS `signupSurveyAnalyticsText`.
pub fn signup_survey_analytics_text(
    reason: Option<&str>,
    source: Option<&str>,
) -> SurveyAnalyticsText {
    SurveyAnalyticsText {
        reason: sanitize(reason, SIGNUP_SURVEY_REASON_MAX),
        survey_source: sanitize(source, SIGNUP_SURVEY_SOURCE_MAX),
    }
}

/// The person properties mapped from the same texts (V3), or `None`
/// when neither text is there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurveyPersonProperties {
    pub signup_survey_reason: Option<String>,
    pub signup_survey_source: Option<String>,
}

/// TS `signupSurveyPersonProperties`.
pub fn signup_survey_person_properties(
    reason: Option<&str>,
    source: Option<&str>,
) -> Option<SurveyPersonProperties> {
    let text = signup_survey_analytics_text(reason, source);
    if text.reason.is_none() && text.survey_source.is_none() {
        return None;
    }
    Some(SurveyPersonProperties {
        signup_survey_reason: text.reason,
        signup_survey_source: text.survey_source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_emails_with_trailing_dots() {
        let text = signup_survey_analytics_text(Some("mail a.b@c.org. now"), None);
        assert_eq!(text.reason.as_deref(), Some("mail [redacted-email]. now"));
        let text = signup_survey_analytics_text(Some("a.b@c.org"), None);
        assert_eq!(text.reason.as_deref(), Some("[redacted-email]"));
        let text = signup_survey_analytics_text(Some("x@y.zz.."), None);
        assert_eq!(text.reason.as_deref(), Some("[redacted-email].."));
    }

    #[test]
    fn leaves_non_emails_alone() {
        for input in ["meet @ noon", "a@b", "a@b.c", "@x.io", "a b@c.org"] {
            let text = signup_survey_analytics_text(Some(input), None);
            // "a b@c.org": the run "b@c.org" is an address and redacts.
            let expected = if input == "a b@c.org" {
                "a [redacted-email]"
            } else {
                input
            };
            assert_eq!(text.reason.as_deref(), Some(expected), "{input}");
        }
    }

    #[test]
    fn trims_and_cuts() {
        let text = signup_survey_analytics_text(Some("  padded  "), None);
        assert_eq!(text.reason.as_deref(), Some("padded"));
        let long = "r".repeat(2500);
        let text = signup_survey_analytics_text(None, Some(&long));
        assert_eq!(text.survey_source.unwrap().encode_utf16().count(), 500);
        assert_eq!(signup_survey_analytics_text(Some("   "), None).reason, None);
        assert_eq!(
            signup_survey_analytics_text(None, None),
            SurveyAnalyticsText::default()
        );
    }

    #[test]
    fn person_properties_absent_when_blank() {
        assert_eq!(signup_survey_person_properties(Some("  "), None), None);
        let props = signup_survey_person_properties(Some("hi"), None).unwrap();
        assert_eq!(props.signup_survey_reason.as_deref(), Some("hi"));
        assert_eq!(props.signup_survey_source, None);
    }
}
