use std::collections::HashSet;

use super::asks::extract_artifact_ids;
use super::deliver::{connect_invite_pair, file_artifact_id, is_unsolicited_direct_key};
use super::mirror::extract_outbound_text;
use super::*;
#[test]
fn unsolicited_and_special_keys_classify() {
    assert!(is_unsolicited_direct_key("invite:abc"));
    assert!(is_unsolicited_direct_key("command:connected:1"));
    assert!(!is_unsolicited_direct_key("msg:m1:text:0"));
    assert_eq!(connect_invite_pair("connect:b1:b2"), Some(("b1", "b2")));
    assert_eq!(file_artifact_id("msg:m1:file:a1"), Some("a1"));
    assert_eq!(file_artifact_id("msg:m1:text:0"), None);
    assert_eq!(provider_of_thread_id("slack:C1"), "slack");
    assert_eq!(provider_of_thread_id("sendblue:g:xx"), "sendblue");
}

#[test]
fn page_links_convert_outside_code() {
    assert_eq!(
        page_links_as_titles("See [the page](page:p1) now.", None),
        "See the page now."
    );
    assert_eq!(
        page_links_as_titles(
            "See [the page](page:p1) now.",
            Some(&|t: &str, id: &str| { format!("[{t}](https://x/{id})") })
        ),
        "See [the page](https://x/p1) now."
    );
    // Fenced and inline code stay as written.
    assert_eq!(
        page_links_as_titles("```\n[a](page:p1)\n```\n[b](page:p2)", None),
        "```\n[a](page:p1)\n```\nb"
    );
    assert_eq!(
        page_links_as_titles("`[a](page:p1)` [b](page:p2)", None),
        "`[a](page:p1)` b"
    );
    // Escaped bracket does not open a link.
    assert_eq!(
        page_links_as_titles("\\[a](page:p1)", None),
        "\\[a](page:p1)"
    );
    // Non-page links untouched.
    assert_eq!(
        page_links_as_titles("[a](https://example.com)", None),
        "[a](https://example.com)"
    );
}

#[test]
fn extract_text_products_and_linked_pages() {
    let linked: HashSet<String> = ["p1".to_owned()].into_iter().collect();
    let blocks = serde_json::json!([
        {"kind": "text", "text": "Intro [Pg](page:p1)"},
        {"kind": "products", "items": [
            {"title": "Widget", "variant": "Large", "price": "$5", "inStock": false, "store": "Shop", "href": "https://x.test/w"}
        ]},
        {"kind": "page", "pageId": "p1", "title": "Linked Page"},
        {"kind": "page", "pageId": "p2", "title": "Solo Page"},
        {"kind": "app"},
        {"kind": "image", "artifactId": "a1"}
    ]);
    let text = extract_outbound_text(&blocks, &linked, None, None);
    assert_eq!(
        text,
        "Intro Pg\nWidget (Large): $5, out of stock (Shop) (https://x.test/w)\nSolo Page\nA connected app sent a card. (Open it in the app.)"
    );
    assert_eq!(extract_artifact_ids(&blocks), vec!["a1".to_owned()]);
}
