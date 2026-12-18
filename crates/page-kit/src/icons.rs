//! The page icon catalogue (PAG-5): `icon-names.json` is the
//! compiled `PAGE_ICONS` list from the vendored TS sources.
//! TS `isPageIcon` is plain set membership.

use std::sync::OnceLock;

static ICON_NAMES: OnceLock<Vec<String>> = OnceLock::new();

fn icon_names() -> &'static [String] {
    ICON_NAMES.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/icon-names.json"))
            .expect("icon-names.json is the compiled PAGE_ICONS list")
    })
}

/// Whether `name` is a kit icon name (TS `isPageIcon`).
pub fn is_page_icon(name: &str) -> bool {
    icon_names().iter().any(|icon| icon == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_membership() {
        assert!(is_page_icon("plane"));
        assert!(is_page_icon("triangle-alert"));
        assert!(!is_page_icon("airplane"));
        assert!(!is_page_icon(""));
        assert!(!icon_names().is_empty());
    }
}
