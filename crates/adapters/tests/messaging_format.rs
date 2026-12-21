//! MSG-25 acceptance: splitting and rendering replies per
//! messenger (F1–F18), plus the recorded TS oracle fixture
//! (acceptance 10: `splitMarkdown` from the TS tree run
//! over the pinned chat 4.44.0 packages).

use rakazo_adapters::messaging_format::FormatPlatform;
use rakazo_adapters::messaging_format::split_markdown;
use rakazo_adapters::messaging_format::telegram::{
    is_markdown_parse_error, telegram_formatted, telegram_plain,
};
use rakazo_adapters::messaging_format::tree::{parse_markdown, plain_text, utf16_len};
use rakazo_adapters::messaging_format::{
    EmojiPlatform, attributed_reply, convert_emoji_placeholders,
};
use serde_json::Value;

const PLATFORMS: [FormatPlatform; 4] = [
    FormatPlatform::Slack,
    FormatPlatform::Telegram,
    FormatPlatform::WhatsApp,
    FormatPlatform::Lark,
];

fn assert_fits(platform: FormatPlatform, parts: &[String]) {
    for part in parts {
        assert!(!part.trim().is_empty(), "{platform:?} blank part: {part:?}");
        let _node =
            parse_markdown(part).unwrap_or_else(|_| panic!("part does not parse: {part:?}"));
        assert!(
            utf16_len(part) <= platform.limit(),
            "{platform:?} part too long ({} > {}): {part:?}",
            utf16_len(part),
            platform.limit()
        );
        for sent in platform.sent_texts(part) {
            assert!(
                platform.sent_measure(&sent) <= platform.limit(),
                "{platform:?} sent text too long ({} > {}): {sent:?}",
                platform.sent_measure(&sent),
                platform.limit()
            );
            assert!(!sent.trim().is_empty(), "{platform:?} blank sent text");
        }
    }
}

fn visible_words(markdown: &str) -> Vec<String> {
    let node = parse_markdown(markdown).expect("parse");
    plain_text(&node)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn words_of_parts(parts: &[String]) -> Vec<String> {
    let joined = parts.join("\n\n");
    visible_words(&joined)
}

/// Acceptance 1 (F2): short, blank and exactly fitting.
#[test]
fn short_blank_and_exact_bodies() {
    for platform in PLATFORMS {
        assert!(split_markdown("", platform).is_empty());
        assert!(split_markdown("  \n\t ", platform).is_empty());
        assert_eq!(split_markdown("hello", platform), vec!["hello".to_owned()]);
    }
    let exact = "x".repeat(4_096);
    assert_eq!(
        split_markdown(&exact, FormatPlatform::Telegram),
        vec![exact.clone()]
    );
    assert_eq!(
        split_markdown(&exact, FormatPlatform::WhatsApp),
        vec![exact]
    );
}

/// Acceptance 2 (F1, F4, F9): 300 generated documents,
/// every platform: parts fit, none blank, words preserved.
#[test]
fn generated_documents_keep_words_and_fit() {
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };
    let fragments = [
        "plain words flowing along here",
        "**bold stretch** and *italic*",
        "a [link](https://example.com/x) inline",
        "`code` and ~~gone~~ text",
        "emoji \u{1f600} and flag \u{1f1fa}\u{1f1f8} pair",
        "numbers 123 and punctuation, yes.",
    ];
    for _ in 0..300 {
        let blocks = 1 + next() % 5;
        let mut doc = String::new();
        for _ in 0..blocks {
            match next() % 6 {
                0 => doc.push_str(&format!("# Heading {}\n\n", next() % 100)),
                1 => doc.push_str("- one item\n- another item here\n\n"),
                2 => doc.push_str("> quoted line\n> more quote\n\n"),
                3 => doc.push_str("```\ncode line\n```\n\n"),
                _ => {
                    let words = 20 + next() % 300;
                    doc.push_str(&fragments[next() % fragments.len()].repeat(words / 3 + 1));
                    doc.push_str("\n\n");
                }
            }
        }
        let expected = visible_words(doc.trim());
        for platform in PLATFORMS {
            let parts = split_markdown(&doc, platform);
            assert!(!parts.is_empty(), "{platform:?} produced nothing");
            assert_fits(platform, &parts);
            assert_eq!(
                words_of_parts(&parts),
                expected,
                "{platform:?} words changed for: {doc:.120}"
            );
        }
    }
}

/// Acceptance 3 (F5, F6): big fence, long list, nested
/// quote, big bold paragraph.
#[test]
fn big_blocks_split_inside_their_shells() {
    let fence = format!("```rust\n{}\n```", "let x = value;\n".repeat(2_400));
    for platform in PLATFORMS {
        let parts = split_markdown(&fence, platform);
        assert!(parts.len() > 1, "{platform:?} fence not split");
        assert_fits(platform, &parts);
        if platform == FormatPlatform::Slack {
            for part in &parts {
                assert!(part.contains("```rust"), "fence shell lost: {part:.60}");
            }
        }
    }

    let list: Vec<String> = (0..200).map(|i| format!("{}. item {}", 7 + i, i)).collect();
    let doc = list.join("\n");
    for platform in PLATFORMS {
        let parts = split_markdown(&doc, platform);
        assert_fits(platform, &parts);
        assert_eq!(words_of_parts(&parts), visible_words(&doc), "{platform:?}");
    }
    // Numbering continues across the split.
    let parts = split_markdown(&doc, FormatPlatform::Slack);
    let mut numbers: Vec<i64> = Vec::new();
    for part in &parts {
        for line in part.lines() {
            if let Some((num, _)) = line.split_once(". item") {
                numbers.push(num.trim().parse().expect("item number"));
            }
        }
    }
    assert_eq!(numbers, (7..207).collect::<Vec<_>>());

    let quote = format!("> outer\n> > inner\n> > > deep {}", "word ".repeat(1_500));
    for platform in PLATFORMS {
        let parts = split_markdown(&quote, platform);
        assert_fits(platform, &parts);
        assert_eq!(
            words_of_parts(&parts),
            visible_words(&quote),
            "{platform:?}"
        );
    }

    let bold = format!("**{}**", "bold words here ".repeat(600));
    for platform in PLATFORMS {
        let parts = split_markdown(&bold, platform);
        assert_fits(platform, &parts);
        assert_eq!(words_of_parts(&parts), visible_words(&bold), "{platform:?}");
    }
}

/// Acceptance 4 (F7): grapheme-safe cuts.
#[test]
fn cuts_never_split_people_seen_characters() {
    let flags = "\u{1f1fa}\u{1f1f8} ".repeat(1_200);
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} ".repeat(800);
    let combining = "e\u{301} ".repeat(2_000);
    let skin = "\u{1f44d}\u{1f3fd} ".repeat(1_500);
    for platform in PLATFORMS {
        for doc in [&flags, &family, &combining, &skin] {
            let parts = split_markdown(doc, platform);
            assert_fits(platform, &parts);
            assert_eq!(
                words_of_parts(&parts),
                visible_words(doc),
                "{platform:?} grapheme words changed"
            );
        }
    }
}

/// Acceptance 5 (F3, F8): reference links in later parts,
/// footnotes, and a link longer than a message.
#[test]
fn references_footnotes_and_long_links() {
    let prose = "Words before and after the reference with [the guide][guide] inside. ".repeat(200);
    let doc = format!("{prose}\n\n[guide]: https://example.com/guide \"Guide\"\n");
    for platform in PLATFORMS {
        let parts = split_markdown(&doc, platform);
        if matches!(
            platform,
            FormatPlatform::Telegram | FormatPlatform::WhatsApp
        ) {
            assert!(parts.len() > 1, "{platform:?} kept one part");
        }
        assert_fits(platform, &parts);
        assert_eq!(words_of_parts(&parts), visible_words(&doc), "{platform:?}");
        let joined = parts.join("\n");
        if parts.len() > 1 {
            assert!(
                joined.contains("https://example.com/guide"),
                "{platform:?} reference not inlined: {joined:.200}"
            );
            assert!(
                !joined.contains("[guide]:"),
                "{platform:?} definition survived a split"
            );
        }
    }

    let foot = format!(
        "{}[^note]: The note text follows here.\n",
        "Claims with support. ".repeat(200)
    );
    let doc = format!("Claim.[^note] {foot}");
    for platform in PLATFORMS {
        let parts = split_markdown(&doc, platform);
        assert_fits(platform, &parts);
        let joined = parts.join("\n");
        assert!(
            joined.contains("[^note]:"),
            "{platform:?} footnote marker lost: {joined:.200}"
        );
        assert!(joined.contains("The note text follows"), "{platform:?}");
    }

    let long_url = format!(
        "See [this reference](https://example.com/{}) for details and more words follow.",
        "a".repeat(5_000)
    );
    for platform in PLATFORMS {
        let parts = split_markdown(&long_url, platform);
        assert!(!parts.is_empty(), "{platform:?}");
        assert_fits(platform, &parts);
        assert!(
            parts.join("").contains(&"a".repeat(4_000)),
            "{platform:?} long link truncated"
        );
    }
}

/// Acceptance 6 (F10): 1,000 nested quotes arrive as text.
#[test]
fn deep_nesting_falls_back_without_overflow() {
    let doc = format!(
        "{}deep text here{}",
        "> ".repeat(1_000),
        " word".repeat(300)
    );
    for platform in PLATFORMS {
        let parts = split_markdown(&doc, platform);
        assert!(!parts.is_empty(), "{platform:?}");
        let joined = parts.join("\n");
        assert!(
            joined.contains("deep text here"),
            "{platform:?}: {joined:.120}"
        );
    }
}

/// Acceptance 7 (F12): names beside or above the reply.
#[test]
fn attributed_reply_shapes() {
    let slack = Some(FormatPlatform::Slack);
    assert_eq!(
        attributed_reply(slack, "Ada", "just words"),
        "Ada: just words"
    );
    assert_eq!(
        attributed_reply(slack, "Ada", "- one\n- two"),
        "Ada:\n\n- one\n- two"
    );
    assert_eq!(
        attributed_reply(slack, "Ada", "# Head\n\nbody"),
        "Ada:\n\n# Head\n\nbody"
    );
    assert_eq!(
        attributed_reply(slack, "Ada", "```\ncode\n```"),
        "Ada:\n\n```\ncode\n```"
    );
    assert_eq!(
        attributed_reply(slack, "Ada", "| A |\n| --- |\n| 1 |"),
        "Ada:\n\n| A |\n| --- |\n| 1 |"
    );
    assert_eq!(attributed_reply(None, "Ada", "- one"), "Ada: - one");
    assert_eq!(
        attributed_reply(Some(FormatPlatform::Telegram), "Ada", "> quoted"),
        "Ada:\n\n> quoted"
    );
}

/// Acceptance 8 (F14–F16): Telegram escapes and fallbacks.
#[test]
fn telegram_rendering_and_fallback_text() {
    let formatted = telegram_formatted("_ * [ ] ( ) ~ ` > # + - = | { } . ! \\ end").unwrap();
    for escaped in [
        "\\_", "\\*", "\\[", "\\]", "\\(", "\\)", "\\~", "\\`", "\\>", "\\#", "\\+", "\\-", "\\=",
        "\\|", "\\{", "\\}", "\\.", "\\!", "\\\\",
    ] {
        assert!(
            formatted.contains(escaped),
            "missing {escaped} in {formatted}"
        );
    }
    let code = telegram_formatted("text `a`b\\c` more").unwrap();
    assert_eq!(code, "text `a`b\\\\c\\` more");
    let link = telegram_formatted("[label](https://example.com/a(b)c)").unwrap();
    assert!(link.contains("(https://example.com/a(b\\)c)"), "{link}");

    // Fallback label rules (F15).
    assert_eq!(
        telegram_plain("[site](https://example.com)"),
        "site (https://example.com)"
    );
    assert_eq!(
        telegram_plain("[https://example.com](https://example.com)"),
        "https://example.com"
    );
    assert_eq!(
        telegram_plain("[example.com](https://example.com)"),
        "example.com"
    );
    assert_eq!(
        telegram_plain("[example.com](https://example.com/)"),
        "example.com"
    );
    assert_eq!(
        telegram_plain("[mail us](mailto:a@b.com)"),
        "mail us (mailto:a@b.com)"
    );
    assert_eq!(telegram_plain("[a@b.com](mailto:a@b.com)"), "a@b.com");
    assert_eq!(
        telegram_plain("![](https://e.com/i.png)"),
        "https://e.com/i.png"
    );
    assert_eq!(
        telegram_plain("![photo](https://e.com/i.png)"),
        "photo (https://e.com/i.png)"
    );

    assert!(is_markdown_parse_error(
        "Bad Request: can't parse entities: Character '...' is reserved"
    ));
    assert!(is_markdown_parse_error(
        "Bad Request: can't parse caption entities: x"
    ));
    assert!(!is_markdown_parse_error("Bad Request: chat not found"));
    assert!(!is_markdown_parse_error(""));
}

/// Acceptance 9 (F17, F18): WhatsApp and Lark limits with
/// two-byte and four-byte characters.
#[test]
fn whatsapp_and_lark_limits_count_bytes_and_units() {
    let doc = format!("{} éé {}", "\u{1f600} ".repeat(900), "mot ".repeat(900));
    let parts = split_markdown(&doc, FormatPlatform::WhatsApp);
    assert_fits(FormatPlatform::WhatsApp, &parts);
    assert_eq!(words_of_parts(&parts), visible_words(&doc));

    let doc = "é ".repeat(15_000);
    let parts = split_markdown(&doc, FormatPlatform::Lark);
    assert!(parts.len() > 1);
    assert_fits(FormatPlatform::Lark, &parts);
    for part in &parts {
        let _node = parse_markdown(part).unwrap();
        for sent in FormatPlatform::Lark.sent_texts(part) {
            assert!(sent.len() <= 28_000, "lark part over byte limit");
        }
    }
}

/// Emoji placeholders resolve per platform (F13/F14 sent).
#[test]
fn emoji_placeholders_convert() {
    assert_eq!(
        convert_emoji_placeholders("a {{emoji:thumbs_up}} b", EmojiPlatform::Slack),
        "a :+1: b"
    );
    assert_eq!(
        convert_emoji_placeholders("a {{emoji:thumbs_up}} b", EmojiPlatform::Gchat),
        "a \u{1f44d} b"
    );
    assert_eq!(
        convert_emoji_placeholders("{{emoji:unknown_thing}}", EmojiPlatform::Slack),
        ":unknown_thing:"
    );
    assert_eq!(
        convert_emoji_placeholders("no placeholders", EmojiPlatform::Slack),
        "no placeholders"
    );
}

/// Acceptance 10: recorded TS `splitMarkdown` parts.
#[test]
fn matches_recorded_typescript_parts() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/messaging_format_oracle.json"))
            .expect("fixture parses");
    let platform_of = |name: &str| match name {
        "slack" => FormatPlatform::Slack,
        "telegram" => FormatPlatform::Telegram,
        "whatsapp" => FormatPlatform::WhatsApp,
        "lark" => FormatPlatform::Lark,
        other => panic!("unknown platform {other}"),
    };
    for entry in fixture.as_array().expect("fixture array") {
        let body = entry["body"].as_str().expect("body");
        for (name, expected) in entry["parts"].as_object().expect("parts") {
            let platform = platform_of(name);
            let got = split_markdown(body, platform);
            let expected: Vec<String> = expected
                .as_array()
                .expect("parts array")
                .iter()
                .map(|part| part.as_str().expect("part").to_owned())
                .collect();
            assert_eq!(got, expected, "{name} parts for body: {body:.100}");
        }
    }
}
