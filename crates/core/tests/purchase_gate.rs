//! BIL-18 core cases (17-20), ported from
//! `purchase-gate.test.ts`: the probe, page text
//! bounds, stored-approval wholeness, and the card.

use serde_json::{Value, json};

use rakazo_core::purchase_gate::{
    AmountSource, PurchaseApproval, PurchaseItem, PurchaseProbe, page_text, purchase_approval_of,
    purchase_card, purchase_probe,
};

type DesktopProbe = (bool, Vec<(i64, i64)>, bool, bool, usize, usize);

fn desktop(args: Value) -> Option<DesktopProbe> {
    match purchase_probe("computer_act", &args) {
        Some(PurchaseProbe::Desktop {
            enter,
            points,
            unplaced,
            unchecked,
            presses,
            acts,
        }) => Some((
            enter,
            points.iter().map(|p| (p.x, p.y)).collect(),
            unplaced,
            unchecked,
            presses,
            acts,
        )),
        _ => None,
    }
}

#[test]
fn probe_browser_and_desktop() {
    // browser_act: only clicks ask, with kind and ref.
    let probe = purchase_probe(
        "browser_act",
        &json!({ "actions": [{ "kind": "click", "ref": " e1 " }, { "kind": "fill", "ref": "e2" }] }),
    );
    assert!(matches!(
        probe,
        Some(PurchaseProbe::Browser { presses: 1, acts: 2, .. })
    ));
    assert!(purchase_probe(
        "browser_act",
        &json!({ "actions": [{ "kind": "fill", "ref": "e2" }] })
    )
    .is_none());

    // First click placed; anything after a click,
    // key, typing, wait or scroll is not.
    let click = json!({ "kind": "click", "x": 5, "y": 6 });
    let placed = desktop(json!({ "actions": [click] })).expect("probe");
    assert_eq!(placed.1, vec![(5, 6)]);
    assert!(!placed.2);
    for before in [
        click.clone(),
        json!({ "kind": "key", "key": "Tab" }),
        json!({ "kind": "type", "text": "4242" }),
        json!({ "kind": "wait", "ms": 100 }),
        json!({ "kind": "scroll", "direction": "down" }),
        json!({ "kind": "down", "x": 1, "y": 1 }),
    ] {
        let probed = desktop(json!({ "actions": [before, { "kind": "click", "x": 9, "y": 9 }] }))
            .expect("probe");
        assert!(probed.2, "unplaced after {before}");
    }
    // Moves only place the pointer.
    let probed = desktop(json!({ "actions": [{ "kind": "move", "x": 1, "y": 2 }, click] }))
        .expect("probe");
    assert_eq!(probed.1, vec![(5, 6)]);
    assert!(!probed.2);
    // An up is checked at the pointer and its own spot.
    let probed = desktop(
        json!({ "actions": [{ "kind": "move", "x": 1, "y": 2 }, { "kind": "up", "x": 99, "y": 99 }] }),
    )
    .expect("probe");
    assert_eq!(probed.1, vec![(1, 2), (99, 99)]);
    assert!(!probed.2);
    let probed = desktop(json!({ "actions": [{ "kind": "up", "x": 99, "y": 99 }] })).expect("probe");
    assert_eq!(probed.1, vec![(99, 99)]);
    assert!(probed.2, "no pointer yet");
    let probed = desktop(json!({ "actions": [{ "kind": "up" }] })).expect("probe");
    assert!(probed.1.is_empty() && probed.2);
    let probed = desktop(json!({ "actions": [{ "kind": "click" }] })).expect("probe");
    assert!(probed.1.is_empty() && probed.2);
    // Rounded as the desktop rounds.
    let probed = desktop(json!({ "actions": [{ "kind": "click", "x": 5.4, "y": 6.6 }] }))
        .expect("probe");
    assert_eq!(probed.1, vec![(5, 7)]);
    // A right-click presses nothing.
    assert!(desktop(json!({ "actions": [{ "kind": "click", "x": 5, "y": 6, "button": "right" }] }))
        .is_none());
    // Enter key submits; plain typing does not.
    let probed = desktop(json!({ "actions": [{ "kind": "key", "key": "Return" }] })).expect("probe");
    assert!(probed.0);
    assert!(desktop(json!({ "actions": [{ "kind": "type", "text": "Ada Lovelace" }] })).is_none());
    // Typing a line break, or only spaces, presses.
    for text in ["\n", "done\r", " ", "  "] {
        let probed = desktop(json!({ "actions": [{ "kind": "type", "text": text }] }))
            .expect("probe");
        assert!(probed.0, "{text:?}");
    }
    // Every submitting key, modifiers either way.
    for key in [
        "Return",
        "KP_Enter",
        "enter",
        "ISO_Enter",
        "Linefeed",
        "space",
        "KP_Space",
        "shift+Return",
        "ctrl+alt+Return",
        "Return+a",
    ] {
        let probed = desktop(json!({ "actions": [{ "kind": "key", "key": key }] }))
            .unwrap_or_else(|| panic!("{key} submits"));
        assert!(probed.0, "{key}");
    }
    for step in [
        json!({ "kind": "key", "key": "a", "modifiers": ["Return"] }),
        json!({ "kind": "key", "key": "Tab", "modifiers": ["shift", "space"] }),
    ] {
        assert!(desktop(json!({ "actions": [step] })).expect("probe").0);
    }
    for key in ["Tab", "Escape", "a", "ctrl+a", "shift+Tab", "ctrl+Home"] {
        assert!(desktop(json!({ "actions": [{ "kind": "key", "key": key }] })).is_none(), "{key}");
    }
    // A press after a focus that opens a URL is unchecked.
    let probed = desktop(
        json!({ "actions": [{ "kind": "focus", "uri": "https://x.test" }, { "kind": "key", "key": "Return" }] }),
    )
    .expect("probe");
    assert!(probed.3, "unchecked after opened");
}

#[test]
fn page_text_bounds_and_invisibles() {
    assert_eq!(page_text("  Pay\u{200b}   now\u{202e} ", 80), "Pay now");
    let label = format!("{}😀tail", "a".repeat(79));
    let shown = page_text(&label, 80);
    assert_eq!(shown, format!("{}😀", "a".repeat(79)));
    assert_eq!(shown.chars().count(), 80);
    let amount = format!("{}😀", "1".repeat(39));
    assert_eq!(page_text(&amount, 40).chars().count(), 40);
}

fn approval_with(items: Value) -> PurchaseApproval {
    PurchaseApproval {
        steps: vec![],
        site: "freshcart.test".to_owned(),
        label: "Place order".to_owned(),
        amount: "$9".to_owned(),
        amount_source: AmountSource::Button,
        total: None,
        items: rakazo_core::purchase_gate::with_items(Some(&items), &page_text),
    }
}

#[test]
fn stored_approval_wholeness() {
    let good = json!({
        "steps": [0, 3],
        "site": "shop.example.test:8443",
        "label": "",
        "amount": "",
        "amountSource": "page"
    });
    assert_eq!(purchase_approval_of(Some(&good)).expect("whole").to_value(), good);
    let hostless = json!({
        "steps": [0, 3],
        "site": "",
        "label": "Pay $5",
        "amount": "$5",
        "amountSource": "page"
    });
    let parsed = purchase_approval_of(Some(&hostless)).expect("hostless whole");
    assert_eq!(parsed.to_value(), hostless);
    let card = purchase_card(&parsed);
    assert_eq!(card.title, "Complete a payment on this page?");
    for bad in [
        Value::Null,
        json!("x"),
        json!({ "steps": [-1], "site": "a.test", "label": "", "amount": "" }),
        json!({ "steps": [1.5], "site": "a.test", "label": "", "amount": "" }),
        json!({ "steps": "1", "site": "a.test", "label": "", "amount": "" }),
        json!({ "steps": [], "site": "bad site", "label": "", "amount": "" }),
        json!({ "steps": [], "site": "a.test", "label": 1, "amount": "" }),
        json!({ "steps": [24], "site": "a.test", "label": "", "amount": "" }),
    ] {
        assert!(purchase_approval_of(Some(&bad)).is_none(), "{bad}");
    }
    assert!(purchase_approval_of(None).is_none());

    // Stored order lines read as page text; the
    // card's own labels and shapeless lines drop.
    let approval = approval_with(json!([
        { "name": " Bananas\u{202e} \u{1f} × 6\u{7}", "amount": "$3.00" },
        { "name": "No amount" },
        { "name": "Amount on the button", "amount": "$1" },
        { "name": "On the button", "amount": "$1" },
        { "name": "Total due", "amount": "$1" },
        { "name": "Button: \"Place order\"", "amount": "$1" },
        "Delivery $6.00",
        { "name": "", "amount": "$1" },
    ]));
    assert_eq!(
        approval.items,
        vec![PurchaseItem {
            name: "Bananas × 6".to_owned(),
            amount: "$3.00".to_owned(),
        }]
    );
    assert!(approval_with(json!("Bananas")).items.is_empty());
    assert!(approval_with(json!([])).items.is_empty());
}

const CHECKED: &str =
    "The button label and total are read from the page. The bot has not checked them.";

#[test]
fn card_shapes() {
    let empty = PurchaseApproval {
        steps: vec![],
        site: "a_b*.test".to_owned(),
        label: String::new(),
        amount: String::new(),
        amount_source: AmountSource::Page,
        total: None,
        items: vec![],
    };
    let card = purchase_card(&empty);
    assert!(card.once_only);
    assert_eq!(card.title, "Pay on a\\_b\\*.test?");
    assert_eq!(card.lines, vec![CHECKED.to_owned()]);
    assert!(card.receipt.items.is_empty());
    assert!(card.receipt.more.is_none());

    let shop = PurchaseApproval {
        steps: vec![],
        site: "shop.test".to_owned(),
        label: "Pay $5".to_owned(),
        amount: "$5".to_owned(),
        amount_source: AmountSource::Page,
        total: None,
        items: vec![],
    };
    assert_eq!(
        purchase_card(&shop).lines,
        vec![
            "Button: \"Pay $5\"".to_owned(),
            "Total on the page: $5".to_owned(),
            CHECKED.to_owned(),
        ]
    );
    let mut button = shop.clone();
    button.amount_source = AmountSource::Button;
    assert_eq!(purchase_card(&button).lines[1], "Amount on the button: $5");
    let mut with_total = button.clone();
    with_total.total = Some("$12".to_owned());
    assert_eq!(
        purchase_card(&with_total).lines,
        vec![
            "Button: \"Pay $5\"".to_owned(),
            "Amount on the button: $5".to_owned(),
            "Total on the page: $12".to_owned(),
            CHECKED.to_owned(),
        ]
    );
    assert_eq!(purchase_card(&with_total).receipt.total.as_deref(), Some("$12"));

    // Items: 0, 8, 12 and 30.
    let item = |n: usize| PurchaseItem {
        name: format!("Item {n}"),
        amount: "$1".to_owned(),
    };
    let mut cart = PurchaseApproval {
        steps: vec![],
        site: "freshcart.test".to_owned(),
        label: "Pay $23.40".to_owned(),
        amount: "$23.40".to_owned(),
        amount_source: AmountSource::Button,
        total: None,
        items: vec![],
    };
    cart.items = vec![
        PurchaseItem {
            name: "Bananas × 6".to_owned(),
            amount: "$3.00".to_owned(),
        },
        PurchaseItem {
            name: "Oat milk 1L × 2".to_owned(),
            amount: "$8.40".to_owned(),
        },
        PurchaseItem {
            name: "Delivery".to_owned(),
            amount: "$6.00".to_owned(),
        },
    ];
    let card = purchase_card(&cart);
    assert_eq!(card.lines[1], "Bananas × 6: $3.00");
    assert_eq!(card.receipt.items.len(), 3);
    assert_eq!(
        card.lines.last().unwrap(),
        "The button label, items and total are read from the page. The bot has not checked them."
    );
    for (count, listed, more_line) in [
        (8usize, 8usize, None),
        (12, 7, Some("and 5 more")),
        (30, 7, Some("and 23+ more")),
    ] {
        cart.items = (0..count).map(item).collect();
        let card = purchase_card(&cart);
        assert_eq!(card.receipt.items.len(), listed, "count {count}");
        match more_line {
            Some(line) => {
                assert_eq!(card.lines[8], line, "count {count}");
                let more = card.receipt.more.as_ref().expect("more");
                assert_eq!(more.count, count - listed);
                assert_eq!(more.at_least, count >= 30);
            }
            None => assert!(card.receipt.more.is_none()),
        }
    }
    cart.items = vec![];
    assert_eq!(purchase_card(&cart).lines, purchase_card(&PurchaseApproval {
        label: "Pay $23.40".to_owned(),
        amount: "$23.40".to_owned(),
        ..cart.clone()
    }).lines);
}
