//! Readable organization names (ORG-2 B9): the trimmed
//! name when it is 1 to 60 UTF-16 units and the TS
//! display-name rule accepts it (has a letter or digit and
//! is not an opaque generated id). TS sources:
//! `packages/contracts/src/spaces/spaces-rpc.ts` (`spaceName`)
//! and `packages/core/src/bots/display-name.ts`, via
//! `normalizeSpaceName` in `packages/db/src/spaces/spaces.ts`.

/// The trimmed name if readable (1–60 UTF-16 units, has a
/// letter or digit, not an opaque id), else `None`.
pub(crate) fn readable(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let units = trimmed.encode_utf16().count();
    if units == 0 || units > 60 {
        return None;
    }
    if rakazo_auth::social::display_name(Some(trimmed), "").is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_rules() {
        assert_eq!(readable("  Studio  ").as_deref(), Some("Studio"));
        assert_eq!(readable("!!!"), None);
        assert_eq!(readable("   "), None);
        assert_eq!(readable(""), None);
        // A UUID reads as a generated id.
        assert_eq!(readable("3f8a2c1e-9b4d-4e5f-a6b7-c8d9e0f1a2b3"), None);
        // 16 hex characters do not (the trap in the plan):
        // only the UUID shape and the 24-char rule are opaque.
        assert_eq!(
            readable("a1b2c3d4e5f60718").as_deref(),
            Some("a1b2c3d4e5f60718")
        );
        // 60 UTF-16 units pass, 61 do not; an emoji counts 2.
        assert_eq!(readable(&"a".repeat(60)).map(|s| s.len()), Some(60));
        assert_eq!(readable(&"a".repeat(61)), None);
        let with_emoji = format!("{}x", "🚀".repeat(29));
        assert!(readable(&with_emoji).is_some());
        let over_emoji = format!("{}xyz", "🚀".repeat(29));
        assert_eq!(readable(&over_emoji), None);
        // An emoji beside a letter is readable; alone it is not.
        assert!(readable("🚀 Launch").is_some());
        assert_eq!(readable("🚀"), None);
        // No letter or digit at all.
        assert_eq!(readable("---"), None);
    }
}
